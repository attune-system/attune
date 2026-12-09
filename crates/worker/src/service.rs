//! Worker Service Module
//!
//! Main service orchestration for the Attune Worker Service.
//! Manages worker registration, heartbeat, message consumption, and action execution.
//!
//! ## Startup Sequence
//!
//! 1. Connect to database and message queue
//! 2. Load runtimes from database → create `ProcessRuntime` instances
//! 3. Register worker and set up MQ infrastructure
//! 4. **Verify runtime versions** — run verification commands for each registered
//!    `RuntimeVersion` to determine which are available on this host/container
//! 5. **Set up runtime environments** — create per-version environments for packs
//! 6. Start heartbeat, execution consumer, pack registration consumer, and cancel consumer

use attune_common::auth::WorkerTokenProvider;
use attune_common::config::Config;
use attune_common::db::Database;
use attune_common::error::{Error, Result};
use attune_common::models::{pack_install::PackInstallStatus, Execution, ExecutionStatus};
use attune_common::mq::{
    config::MessageQueueConfig as MqConfig, consumer::SubscriptionObservation, routing_keys,
    ActionChangedPayload, Connection, Consumer, ConsumerConfig, ExecutionCancelRequestedPayload,
    ExecutionCompletedPayload, ExecutionStatusChangedPayload, MessageEnvelope, MessageType,
    MqError, PackChangedPayload, PackDeletedPayload, PackRegisteredPayload,
    PackTestRequestedPayload, Publisher, PublisherConfig, RuntimeChangedPayload,
};
use attune_common::repositories::{
    execution::{ExecutionRepository, ExecutionTransition, WorkerExecutionAssignment},
    recorded_consumer_observations::RecordedConsumerIdentity,
    worker_delivery::WorkerDeliveryRepository,
    FindById, FindByRef, PackInstallRepository, PackRepository, PackTestRepository,
};
use attune_common::runtime_cache::{
    purge_pack_runtime_environments, RUNTIME_ENVIRONMENT_CLEANUP_RETRY_DELAY,
};
use attune_common::runtime_detection::runtime_aliases_match_filter;
use attune_common::schema::RefValidator;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{debug, error, info, warn};

use crate::artifacts::ArtifactManager;
use crate::env_setup;
use crate::executor::ActionExecutor;
use crate::heartbeat::HeartbeatManager;
use crate::registration::WorkerRegistration;
use crate::runtime::local::LocalRuntime;
use crate::runtime::native::NativeRuntime;
use crate::runtime::process::ProcessRuntime;
use crate::runtime::RuntimeRegistry;
use crate::runtime_detect::DetectedRuntime;
use crate::secrets::SecretManager;
use crate::version_verify;

use attune_common::repositories::runtime::RuntimeRepository;
use attune_common::repositories::List;

/// Controls how the worker initializes its runtime environment.
///
/// The standard `attune-worker` binary uses `Worker` mode with proactive
/// setup at startup, while the `attune-agent` binary uses `Agent` mode
/// with lazy (on-demand) initialization.
#[derive(Debug, Clone)]
pub enum StartupMode {
    /// Full worker mode: proactive environment setup, full version
    /// verification sweep at startup. Used by `attune-worker`.
    Worker,

    /// Agent mode: lazy environment setup (on first use), on-demand
    /// version verification, auto-detected runtimes. Used by `attune-agent`.
    Agent {
        /// Runtimes detected by the auto-detection module.
        detected_runtimes: Vec<DetectedRuntime>,
    },
}

/// Message payload for execution.scheduled events
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionScheduledPayload {
    pub execution_id: i64,
    pub action_ref: String,
    pub worker_id: i64,
    #[serde(default)]
    pub release_id: Option<i64>,
    #[serde(default)]
    pub release_digest: Option<String>,
    #[serde(default)]
    pub scheduled_attempt_updated_at: Option<chrono::DateTime<Utc>>,
    #[serde(default)]
    pub worker_instance: Option<uuid::Uuid>,
    #[serde(default)]
    pub recorded_worker_boot: Option<uuid::Uuid>,
}

impl ExecutionScheduledPayload {
    fn recorded_assignment(
        &self,
        local_registration: (i64, uuid::Uuid),
    ) -> Result<Option<WorkerExecutionAssignment>> {
        let Some(instance) = self.recorded_worker_boot else {
            return Ok(None);
        };
        if (self.worker_id, instance) != local_registration {
            return Err(Error::PermissionDenied(
                "Recorded delivery targets another worker registration".into(),
            ));
        }
        let scheduled_at = self.scheduled_attempt_updated_at.ok_or_else(|| {
            Error::PermissionDenied("Recorded delivery is missing its scheduling attempt".into())
        })?;
        Ok(Some(WorkerExecutionAssignment {
            instance,
            scheduled_at,
            pack_release: self.release_id,
            pack_release_digest: self.release_digest.clone(),
            recorded: true,
        }))
    }
}

fn filter_runtime_names_for_worker(
    runtime_names: &[String],
    worker_filter: Option<&[String]>,
) -> Vec<String> {
    match worker_filter {
        Some(worker_filter) => runtime_names
            .iter()
            .filter(|name| runtime_aliases_match_filter(&[(*name).clone()], worker_filter))
            .cloned()
            .collect(),
        None => runtime_names.to_vec(),
    }
}

async fn refresh_runtime_version_capabilities_for_registration(
    db_pool: &PgPool,
    runtime_filter: Option<&[String]>,
    registration: &Arc<RwLock<WorkerRegistration>>,
    child_environment: &attune_common::child_process_environment::ChildProcessEnvironment,
) {
    let capability = version_verify::collect_runtime_versions_capability(
        db_pool,
        runtime_filter,
        child_environment,
    )
    .await;

    let mut reg = registration.write().await;
    reg.add_capability(
        version_verify::RUNTIME_VERSIONS_CAPABILITY_KEY.to_string(),
        capability,
    );

    if let Err(e) = reg.update_capabilities().await {
        warn!(
            "Failed to refresh worker runtime version capabilities: {}",
            e
        );
    }
}

async fn abort_and_join(handle: &mut Option<JoinHandle<()>>) {
    if let Some(handle) = handle.take() {
        handle.abort();
        let _ = handle.await;
    }
}

/// The total execution-drain budget includes a small reserved cancellation
/// window. Graceful service shutdown does not cancel an action until that
/// window; user cancellation and action deadlines remain independent.
pub(crate) async fn drain_execution_tasks(
    tasks: &mut JoinSet<()>,
    tokens: &Mutex<HashMap<i64, CancellationToken>>,
    budget: Duration,
) -> bool {
    let cleanup = budget.min(Duration::from_secs(5));
    let deadline = tokio::time::Instant::now() + budget;
    let drain = async {
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                warn!(%error, "Execution task failed during shutdown");
            }
        }
    };
    if tokio::time::timeout(budget - cleanup, drain).await.is_ok() {
        return false;
    }
    warn!("Worker shutdown drain expired; cancelling unfinished executions");
    for token in tokens.lock().await.values() {
        token.cancel();
    }
    let cleanup = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout_at(deadline, cleanup).await.is_err() {
        warn!("Worker shutdown cleanup expired; aborting and joining unfinished tasks");
        tasks.shutdown().await;
    }
    true
}

/// Keep the handler (including its candidate roots) alive when its MQ caller is
/// aborted. Shutdown must stop admission, join that caller, then await the tracker.
fn own_pack_test_handler<F>(
    tasks: &tokio_util::task::TaskTracker,
    cancellation: CancellationToken,
    handler: F,
) -> impl std::future::Future<Output = attune_common::mq::MqResult<()>> + Send
where
    F: std::future::Future<Output = attune_common::mq::MqResult<()>> + Send + 'static,
{
    let cancel_on_drop = cancellation.drop_guard();
    let task = tasks.spawn(handler);
    async move {
        let _cancel_on_drop = cancel_on_drop;
        task.await.map_err(|error| {
            attune_common::mq::MqError::Consume(format!("Pack test handler failed: {error}"))
        })?
    }
}

/// Worker service that manages execution lifecycle
pub struct WorkerService {
    child_environment: attune_common::child_process_environment::ChildProcessEnvironment,
    config: Config,
    db_pool: PgPool,
    registration: Arc<RwLock<WorkerRegistration>>,
    heartbeat: Arc<HeartbeatManager>,
    executor: Arc<ActionExecutor>,
    mq_connection: Arc<Connection>,
    publisher: Arc<Publisher>,
    consumer: Option<Arc<Consumer>>,
    consumer_handle: Option<JoinHandle<()>>,
    recorded_observation: Option<RecordedWorkerObservation>,
    task_reaper_handle: Option<JoinHandle<()>>,
    runtime_tasks: TaskTracker,
    pack_consumer: Option<Arc<Consumer>>,
    pack_consumer_handle: Option<JoinHandle<()>>,
    pack_test_consumer: Option<Arc<Consumer>>,
    pack_test_consumer_handle: Option<JoinHandle<()>>,
    pack_test_tasks: tokio_util::task::TaskTracker,
    cancel_consumer: Option<Arc<Consumer>>,
    cancel_consumer_handle: Option<JoinHandle<()>>,
    metadata_consumer_handle: Option<JoinHandle<()>>,
    worker_id: Option<i64>,
    /// Runtime filter derived from ATTUNE_WORKER_RUNTIMES
    runtime_filter: Option<Vec<String>>,
    /// Base directory for pack files
    packs_base_dir: PathBuf,
    /// Base directory for isolated runtime environments
    runtime_envs_dir: PathBuf,
    /// Transport for distributing pack files to this worker
    pack_transport: Arc<dyn attune_common::pack_transport::PackFileTransport>,
    worker_token_provider: Arc<WorkerTokenProvider>,
    /// Semaphore to limit concurrent executions
    execution_semaphore: Arc<Semaphore>,
    /// Tracks in-flight execution tasks for graceful shutdown
    in_flight_tasks: Arc<Mutex<JoinSet<()>>>,
    /// Maps execution ID → CancellationToken for running processes.
    /// When a cancel request arrives, the token is triggered, causing
    /// the process executor to send SIGTERM → SIGKILL.
    cancel_tokens: Arc<Mutex<HashMap<i64, CancellationToken>>>,
    /// Tracks cancellation requests that arrived before the in-memory token
    /// for an execution had been registered.
    pending_cancellations: Arc<Mutex<HashSet<i64>>>,
    /// Controls whether this worker runs in full `Worker` mode (proactive
    /// environment setup, full version verification) or `Agent` mode (lazy
    /// setup, auto-detected runtimes).
    startup_mode: StartupMode,
}

struct RecordedWorkerObservation {
    identity: Arc<RecordedConsumerIdentity>,
    execution: Option<SubscriptionObservation>,
    cancellation: Option<SubscriptionObservation>,
    renewal: Option<JoinHandle<()>>,
}

impl WorkerService {
    /// Create a new worker service
    pub async fn new(config: Config) -> Result<Self> {
        let child_environment =
            attune_common::child_process_environment::ChildProcessEnvironment::capture_for_service(
                config
                    .worker
                    .as_ref()
                    .map(|worker| worker.passthrough_env.as_slice())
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
        info!("Initializing Worker Service");
        let recorded_identity = RecordedConsumerIdentity::from_environment()?;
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

        // Initialize database
        let db = Database::new_named(
            &config.database,
            attune_common::db::ConnectionIdentity::for_process("worker", "main"),
        )
        .await?;
        let pool = db.pool().clone();
        info!("Database connection established");

        // Initialize message queue connection
        let mq_url = config
            .message_queue
            .as_ref()
            .ok_or_else(|| Error::Internal("Message queue configuration is required".to_string()))?
            .url
            .as_str();

        let mq_connection = Connection::connect(mq_url)
            .await
            .map_err(|e| Error::Internal(format!("Failed to connect to message queue: {}", e)))?;
        info!("Message queue connection established");

        // Setup common message queue infrastructure (exchanges and DLX)
        let mq_config = MqConfig::default();
        match mq_connection.setup_common_infrastructure(&mq_config).await {
            Ok(_) => info!("Common message queue infrastructure setup completed"),
            Err(e) => {
                warn!(
                    "Failed to setup common MQ infrastructure (may already exist): {}",
                    e
                );
            }
        }

        // Initialize message queue publisher
        let publisher = Publisher::new(
            &mq_connection,
            PublisherConfig {
                confirm_publish: true,
                timeout_secs: 30,
                exchange: "attune.executions".to_string(),
            },
        )
        .await
        .map_err(|e| Error::Internal(format!("Failed to create publisher: {}", e)))?;
        info!("Message queue publisher initialized");

        // Initialize worker registration
        let registration_state = WorkerRegistration::new(pool.clone(), &config)
            .with_child_environment(child_environment.clone());
        let worker_name = registration_state.worker_name().to_string();
        let registration = Arc::new(RwLock::new(registration_state));

        // Initialize artifact manager for execution stdout/stderr/result storage.
        // This must use the shared artifacts_dir so the API log streaming endpoints
        // and artifact download routes can see the same files the worker writes.
        // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path -- Artifact storage root is a trusted deployment configuration value.
        let artifact_base_dir = std::path::PathBuf::from(&config.artifacts_dir);
        let artifact_manager = ArtifactManager::new(artifact_base_dir);
        artifact_manager.initialize().await?;

        // Initialize artifacts directory for file-backed artifact storage (shared volume).
        // Execution processes write artifact files here; the API serves them from the same path.
        // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path -- Artifact storage root is a trusted deployment configuration value.
        let artifacts_dir = std::path::PathBuf::from(&config.artifacts_dir);
        if let Err(e) = attune_common::utils::create_shared_dir_all(&artifacts_dir).await {
            warn!(
                "Failed to create artifacts directory '{}': {}. File-backed artifacts may not work.",
                artifacts_dir.display(),
                e,
            );
        } else {
            info!(
                "Artifacts directory initialized at: {}",
                artifacts_dir.display()
            );
        }

        // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path -- Pack/runtime roots are trusted deployment configuration values.
        let packs_base_dir = std::path::PathBuf::from(&config.packs_base_dir);
        // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path -- Pack/runtime roots are trusted deployment configuration values.
        let runtime_envs_dir = std::path::PathBuf::from(&config.runtime_envs_dir);
        cleanup_stale_pack_test_attempts(&runtime_envs_dir.join(".pack-test-attempts"));

        // Determine which runtimes to register based on configuration
        // ATTUNE_WORKER_RUNTIMES env var filters which runtimes this worker handles.
        // If not set, all action runtimes from the database are loaded.
        let runtime_filter: Option<Vec<String>> =
            std::env::var("ATTUNE_WORKER_RUNTIMES").ok().map(|env_val| {
                info!(
                    "Filtering runtimes from ATTUNE_WORKER_RUNTIMES: {}",
                    env_val
                );
                env_val
                    .split(',')
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            });

        // Initialize runtime registry
        let mut runtime_registry = RuntimeRegistry::new();

        // Load runtimes from the database and create ProcessRuntime instances.
        // Each runtime row's `execution_config` JSONB drives how the ProcessRuntime
        // invokes interpreters, manages environments, and installs dependencies.
        // We skip empty or admission-metadata-only configs (e.g., core.native) since
        // they execute binaries directly and don't need a ProcessRuntime wrapper.
        match RuntimeRepository::list(&pool).await {
            Ok(db_runtimes) => {
                let executable_runtimes: Vec<_> = db_runtimes
                    .into_iter()
                    .filter(|r| {
                        attune_common::execution_env::has_runtime_process_configuration(
                            &r.execution_config,
                        )
                    })
                    .collect();

                info!(
                    "Found {} executable runtime(s) in database",
                    executable_runtimes.len()
                );

                for rt in executable_runtimes {
                    let rt_name = rt.name.to_lowercase();

                    // Apply filter if ATTUNE_WORKER_RUNTIMES is set.
                    // Uses alias-aware matching so that e.g. filter "node"
                    // matches DB runtime name "Node.js" (lowercased to "node.js").
                    if let Some(ref filter) = runtime_filter {
                        if !runtime_aliases_match_filter(&rt.aliases, filter) {
                            debug!(
                                "Skipping runtime '{}' (aliases {:?} not in ATTUNE_WORKER_RUNTIMES filter)",
                                rt_name, rt.aliases
                            );
                            continue;
                        }
                    }

                    attune_common::execution_env::validate_runtime_environment(
                        &rt.execution_config,
                    )?;
                    let exec_config = rt.parsed_execution_config();
                    // Recipes use the shared process runner with the captured
                    // definition. A display name must not shadow native/local.
                    if exec_config.lifecycle.is_some() {
                        continue;
                    }
                    let process_runtime = ProcessRuntime::new(
                        rt_name.clone(),
                        exec_config,
                        packs_base_dir.clone(),
                        runtime_envs_dir.clone(),
                    )
                    .with_child_environment(child_environment.clone());
                    runtime_registry.register(Box::new(process_runtime));
                    info!(
                        "Registered ProcessRuntime '{}' from database (ref: {})",
                        rt_name, rt.r#ref
                    );
                }
            }
            Err(e) => {
                warn!(
                    "Failed to load runtimes from database: {}. \
                     Falling back to built-in defaults.",
                    e
                );
            }
        }

        // If no runtimes were loaded from the DB, register built-in defaults
        if runtime_registry.list_runtimes().is_empty() {
            info!("No runtimes loaded from database, registering built-in defaults");

            // Shell runtime (always available) via generic ProcessRuntime
            let shell_runtime = ProcessRuntime::new(
                "shell".to_string(),
                attune_common::models::runtime::RuntimeExecutionConfig {
                    lifecycle: None,
                    interpreter: attune_common::models::runtime::InterpreterConfig {
                        binary: "/bin/bash".to_string(),
                        args: vec![],
                        file_extension: Some(".sh".to_string()),
                    },
                    inline_execution: attune_common::models::runtime::InlineExecutionConfig {
                        strategy: attune_common::models::runtime::InlineExecutionStrategy::TempFile,
                        extension: Some(".sh".to_string()),
                        inject_shell_helpers: true,
                    },
                    environment: None,
                    dependencies: None,
                    env_vars: std::collections::HashMap::new(),
                },
                packs_base_dir.clone(),
                runtime_envs_dir.clone(),
            )
            .with_child_environment(child_environment.clone());
            runtime_registry.register(Box::new(shell_runtime));
            info!("Registered built-in shell ProcessRuntime");

            // Local runtime as catch-all fallback
            let local_runtime =
                LocalRuntime::new().with_child_environment(child_environment.clone());
            runtime_registry.register(Box::new(local_runtime));
            info!("Registered Local runtime (fallback)");
        }

        // Native execution is available alongside interpreter-backed catalog runtimes.
        runtime_registry.register(Box::new(
            NativeRuntime::new().with_child_environment(child_environment.clone()),
        ));
        info!("Registered built-in Native runtime");

        // Validate all registered runtimes
        runtime_registry
            .validate_all()
            .await
            .map_err(|e| Error::Internal(format!("Failed to validate runtimes: {}", e)))?;

        info!(
            "Successfully validated runtimes: {:?}",
            runtime_registry.list_runtimes()
        );

        // Initialize secret manager
        let encryption_key = config.security.encryption_key.clone();
        let secret_manager = SecretManager::new(pool.clone(), encryption_key)?;
        info!("Secret manager initialized");

        // Initialize action executor
        let max_stdout_bytes = config
            .worker
            .as_ref()
            .map(|w| w.max_stdout_bytes)
            .unwrap_or(10 * 1024 * 1024);
        let max_stderr_bytes = config
            .worker
            .as_ref()
            .map(|w| w.max_stderr_bytes)
            .unwrap_or(10 * 1024 * 1024);
        let mirror_runtime_stdout_to_stdio = config.log.mirror_runtime_stdout_to_stdio;
        let mirror_runtime_stderr_to_stdio = config.log.mirror_runtime_stderr_to_stdio;
        let execution_log_retention_policy = config
            .worker
            .as_ref()
            .map(|w| w.execution_log_retention_policy);
        let execution_log_retention_limit = config
            .worker
            .as_ref()
            .map(|w| w.execution_log_retention_limit);

        // Get API URL from environment or construct from server config
        let api_url = configured_api_url
            .clone()
            .unwrap_or_else(|| format!("http://{}:{}", config.server.host, config.server.port));

        // Build JWT config for generating execution-scoped tokens
        let jwt_config = attune_common::auth::jwt::JwtConfig {
            secret: config
                .security
                .jwt_secret
                .clone()
                .unwrap_or_else(|| "insecure_default_secret_change_in_production".to_string()),
            access_token_expiration: config.security.jwt_access_expiration as i64,
            refresh_token_expiration: config.security.jwt_refresh_expiration as i64,
        };

        // Transport calls are made after registration, when this provider is
        // updated with the worker's database ID.
        let worker_token_provider = Arc::new(WorkerTokenProvider::new(
            1,
            "unregistered",
            jwt_config.clone(),
        ));

        // Initialize artifact file transport
        let transport: Arc<dyn attune_common::artifact_transport::ArtifactFileTransport> = {
            let transport_mode = &config.artifacts.transport;
            let transport =
                attune_common::artifact_transport::build_transport_with_worker_token_provider(
                    &config.artifacts_dir,
                    Some(&api_url),
                    Some(worker_token_provider.clone()),
                    transport_mode,
                )?;
            info!(
                "Artifact file transport initialized: mode={}",
                transport.transport_mode()
            );
            Arc::from(transport)
        };

        // Initialize pack file transport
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

        let executor = Arc::new(
            ActionExecutor::new(
                pool.clone(),
                runtime_registry,
                artifact_manager,
                secret_manager,
                max_stdout_bytes,
                max_stderr_bytes,
                mirror_runtime_stdout_to_stdio,
                mirror_runtime_stderr_to_stdio,
                worker_name,
                worker_token_provider.instance_id(),
                config.artifacts.log_segment_writer_config(),
                execution_log_retention_policy,
                execution_log_retention_limit,
                packs_base_dir.clone(),
                artifacts_dir,
                PathBuf::from(&config.runtime_envs_dir), // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path -- runtime_envs_dir is a trusted deployment configuration root, not request-derived input.
                api_url,
                jwt_config,
                transport,
            )
            .with_child_environment(child_environment.clone())
            .with_pack_transport(pack_transport.clone()),
        );

        // Initialize heartbeat manager
        let heartbeat_interval = config
            .worker
            .as_ref()
            .map(|w| w.heartbeat_interval)
            .unwrap_or(30);
        let heartbeat_interval = if recorded_identity.is_some() {
            executor.validate_recorded_installation()?;
            heartbeat_interval.clamp(1, 10)
        } else {
            heartbeat_interval
        };
        let heartbeat = Arc::new(HeartbeatManager::new(
            registration.clone(),
            heartbeat_interval,
        ));

        // Capture the runtime filter for use in env setup
        let runtime_filter_for_service = runtime_filter.clone();

        // Read max concurrent tasks from config
        let max_concurrent_tasks = config
            .worker
            .as_ref()
            .map(|w| w.max_concurrent_tasks)
            .unwrap_or(10);
        info!(
            "Worker configured for max {} concurrent executions",
            max_concurrent_tasks
        );

        Ok(Self {
            child_environment,
            config,
            db_pool: pool,
            registration,
            heartbeat,
            executor,
            mq_connection: Arc::new(mq_connection),
            publisher: Arc::new(publisher),
            consumer: None,
            consumer_handle: None,
            recorded_observation: recorded_identity.map(|identity| RecordedWorkerObservation {
                identity: Arc::new(identity),
                execution: None,
                cancellation: None,
                renewal: None,
            }),
            task_reaper_handle: None,
            runtime_tasks: TaskTracker::new(),
            pack_consumer: None,
            pack_consumer_handle: None,
            pack_test_consumer: None,
            pack_test_consumer_handle: None,
            pack_test_tasks: tokio_util::task::TaskTracker::new(),
            cancel_consumer: None,
            cancel_consumer_handle: None,
            metadata_consumer_handle: None,
            worker_id: None,
            runtime_filter: runtime_filter_for_service,
            packs_base_dir,
            runtime_envs_dir,
            pack_transport,
            worker_token_provider,
            execution_semaphore: Arc::new(Semaphore::new(max_concurrent_tasks)),
            in_flight_tasks: Arc::new(Mutex::new(JoinSet::new())),
            cancel_tokens: Arc::new(Mutex::new(HashMap::new())),
            pending_cancellations: Arc::new(Mutex::new(HashSet::new())),
            startup_mode: StartupMode::Worker,
        })
    }

    /// Set agent-detected runtimes for inclusion in worker registration.
    ///
    /// When the worker is started as `attune-agent`, the agent entrypoint
    /// auto-detects available interpreters and passes them here. During
    /// [`start()`](Self::start), the detection results are stored in the
    /// worker's capabilities as `detected_interpreters` (structured JSON
    /// with binary paths and versions) and the `agent_mode` flag is set.
    ///
    /// This method is a no-op for the standard `attune-worker` binary.
    pub fn with_detected_runtimes(mut self, runtimes: Vec<DetectedRuntime>) -> Self {
        self.startup_mode = StartupMode::Agent {
            detected_runtimes: runtimes,
        };
        self
    }

    /// Start the worker service
    pub async fn start(&mut self) -> Result<()> {
        info!("Starting Worker Service");

        // Detect runtime capabilities and register worker
        let worker_id = {
            let mut reg = self.registration.write().await;
            reg.detect_capabilities(&self.config).await?;
            reg.add_capability(
                attune_common::action_cli::WORKER_CAPABILITY.into(),
                serde_json::json!(cfg!(target_os = "linux")),
            );

            // If running as an agent, store the detected interpreter metadata
            // and set the agent_mode flag before registering.
            if let StartupMode::Agent {
                ref detected_runtimes,
            } = self.startup_mode
            {
                reg.set_detected_runtimes(detected_runtimes.clone());
                reg.set_agent_mode(true);
                info!(
                    "Agent mode: {} detected interpreter(s) will be stored in capabilities",
                    detected_runtimes.len()
                );
            }

            reg.add_capability(
                "log_delivery_instance".into(),
                serde_json::json!(self.worker_token_provider.instance_id()),
            );
            reg.register_with_rollout(
                self.recorded_observation
                    .as_ref()
                    .map(|proof| proof.identity.as_ref()),
            )
            .await?
        };
        self.worker_id = Some(worker_id);
        self.worker_token_provider
            .set_worker_id(worker_id.to_string());
        self.executor.set_worker_id(worker_id);
        self.executor
            .start_log_delivery(
                self.config
                    .worker
                    .as_ref()
                    .map(|w| w.log_delivery.clone())
                    .unwrap_or_default(),
            )
            .await?;

        info!("Worker registered with ID: {}", worker_id);

        // Setup worker-specific message queue infrastructure
        // (includes per-worker execution queue AND pack registration queue)
        let mq_config = MqConfig::default();
        self.mq_connection
            .setup_worker_infrastructure(worker_id, &mq_config)
            .await
            .map_err(|e| {
                Error::Internal(format!("Failed to setup worker MQ infrastructure: {}", e))
            })?;
        info!("Worker-specific message queue infrastructure setup completed");

        // Sync pack files from API if not using a shared volume.
        // This must run before environment setup so that pack directories
        // (and their dependency manifests) are available locally.
        self.sync_all_packs_on_startup().await;

        match &self.startup_mode {
            StartupMode::Worker => {
                // Verify which runtime versions are available on this system.
                // This updates the `available` flag in the database so that
                // `select_best_version()` only considers genuinely present versions.
                self.verify_runtime_versions().await;

                // Proactively set up runtime environments for all registered packs.
                // This runs before we start consuming execution messages so that
                // environments are ready by the time the first execution arrives.
                // Now version-aware: creates per-version environments where needed.
                self.scan_and_setup_environments().await;
            }
            StartupMode::Agent { .. } => {
                // Skip proactive setup — will happen lazily on first execution
                info!(
                    "Agent mode: deferring environment setup and version verification to first use"
                );
            }
        }

        // Start heartbeat
        self.heartbeat.start().await?;

        // Start consuming execution messages
        self.start_execution_consumer().await?;

        // Start consuming pack registration events
        self.start_pack_consumer().await?;

        // Start consuming pack test requests
        self.start_pack_test_consumer().await?;

        // Start consuming cancel requests
        self.start_cancel_consumer().await?;

        // Start metadata invalidation consumer
        self.start_metadata_invalidation_consumer().await?;

        // Reap completed execution tasks continuously so finished JoinSet
        // entries do not accumulate for the lifetime of a busy worker.
        self.start_task_reaper();
        self.start_recorded_observation(worker_id).await?;

        info!("Worker Service started successfully");

        Ok(())
    }

    async fn start_recorded_observation(&mut self, worker: i64) -> Result<()> {
        let Some(recorded) = &mut self.recorded_observation else {
            return Ok(());
        };
        let execution = recorded.execution.clone().ok_or_else(|| {
            Error::invalid_state("Recorded worker execution subscription is missing")
        })?;
        let cancellation = recorded.cancellation.clone().ok_or_else(|| {
            Error::invalid_state("Recorded worker cancellation subscription is missing")
        })?;
        let identity = Arc::clone(&recorded.identity);
        let pool = self.db_pool.clone();
        let executor = Arc::clone(&self.executor);
        let boot = self.registration.read().await.incarnation();
        recorded.renewal = Some(tokio::spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(5));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                let result = tokio::time::timeout(Duration::from_secs(3), async {
                    let mut tx = pool.begin().await?;
                    if execution.is_current()
                        && cancellation.is_current()
                        && WorkerDeliveryRepository::recorded_access_available(&mut tx).await?
                        && execution.is_current()
                        && cancellation.is_current()
                    {
                        identity.publish_worker(&mut tx, worker).await?;
                        // The scheduler cannot read the descriptor until commit.
                        executor.record_installed_boot(boot)?;
                    } else {
                        identity.publish(&mut tx, None).await?;
                    }
                    tx.commit().await?;
                    Ok::<(), Error>(())
                })
                .await;
                if !matches!(result, Ok(Ok(()))) {
                    warn!("Unable to update the recorded worker observation");
                }
            }
        }));
        Ok(())
    }

    /// Verify which runtime versions are available on this host/container.
    ///
    /// Runs each version's verification commands (from `distributions` JSONB)
    /// and updates the `available` flag in the database. This ensures that
    /// `select_best_version()` only considers versions whose interpreters
    /// are genuinely present.
    async fn verify_runtime_versions(&self) {
        let filter_refs: Option<Vec<String>> = self.runtime_filter.clone();
        let filter_slice: Option<&[String]> = filter_refs.as_deref();

        let result = version_verify::verify_all_runtime_versions(
            &self.db_pool,
            filter_slice,
            &self.child_environment,
        )
        .await;

        if !result.errors.is_empty() {
            warn!(
                "Runtime version verification completed with {} error(s): {:?}",
                result.errors.len(),
                result.errors,
            );
        } else {
            info!(
                "Runtime version verification complete: {} checked, \
                 {} available, {} unavailable",
                result.total_checked, result.available, result.unavailable,
            );
        }

        refresh_runtime_version_capabilities_for_registration(
            &self.db_pool,
            filter_slice,
            &self.registration,
            &self.child_environment,
        )
        .await;
    }

    /// Sync all registered packs from the API if using API-based pack transport.
    ///
    /// On startup, ensures that all packs from the database are available
    /// locally before runtime environment setup begins.
    async fn sync_all_packs_on_startup(&self) {
        if self.pack_transport.transport_mode() == "volume" {
            debug!("Pack transport is volume-based — skipping startup sync");
            return;
        }

        info!(
            "Syncing all packs via {} transport...",
            self.pack_transport.transport_mode()
        );

        let packs = match attune_common::repositories::PackRepository::list(&self.db_pool).await {
            Ok(packs) => packs,
            Err(e) => {
                warn!("Failed to list packs for startup sync: {}", e);
                return;
            }
        };

        let mut synced = 0;
        let mut skipped = 0;
        let mut errors = 0;

        for pack in &packs {
            let Some(release_id) = pack.active_release else {
                skipped += 1;
                continue;
            };
            let release = match attune_common::repositories::PackReleaseRepository::find_by_id(
                &self.db_pool,
                release_id,
            )
            .await
            {
                Ok(Some(release)) => release,
                Ok(None) => {
                    errors += 1;
                    warn!(
                        "Active release {} for pack '{}' was not found",
                        release_id, pack.r#ref
                    );
                    continue;
                }
                Err(error) => {
                    errors += 1;
                    warn!(
                        "Failed to load active release for pack '{}': {}",
                        pack.r#ref, error
                    );
                    continue;
                }
            };
            if self
                .pack_transport
                .is_release_local(&pack.r#ref, &release.digest)
                .await
            {
                skipped += 1;
                continue;
            }

            match self
                .pack_transport
                .sync_release(&pack.r#ref, release.id, &release.digest)
                .await
            {
                Ok(_) => {
                    synced += 1;
                    debug!("Synced pack '{}'", pack.r#ref);
                }
                Err(e) => {
                    errors += 1;
                    warn!("Failed to sync pack '{}': {}", pack.r#ref, e);
                }
            }
        }

        info!(
            "Pack startup sync complete: {} synced, {} already local, {} errors (of {} total)",
            synced,
            skipped,
            errors,
            packs.len()
        );
    }

    /// Scan all registered packs and create missing runtime environments.
    async fn scan_and_setup_environments(&self) {
        let Some(worker_id) = self.worker_id else {
            warn!("Skipping environment startup scan because worker is not registered yet");
            return;
        };
        let filter_refs: Option<Vec<String>> = self.runtime_filter.clone();
        let filter_slice: Option<&[String]> = filter_refs.as_deref();

        let result = env_setup::scan_and_setup_all_environments(
            &self.db_pool,
            worker_id,
            filter_slice,
            &self.packs_base_dir,
            &self.runtime_envs_dir,
            &self.child_environment,
        )
        .await;

        if !result.errors.is_empty() {
            warn!(
                "Environment startup scan completed with {} error(s): {:?}",
                result.errors.len(),
                result.errors,
            );
        } else {
            info!(
                "Environment startup scan completed: {} pack(s) scanned, \
                 {} environment(s) ensured, {} skipped",
                result.packs_scanned, result.environments_created, result.environments_skipped,
            );
        }
    }

    /// Start consuming pack.registered events from the per-worker packs queue.
    async fn start_pack_consumer(&mut self) -> Result<()> {
        let worker_id = self
            .worker_id
            .ok_or_else(|| Error::Internal("Worker not registered".to_string()))?;

        let queue_name = format!("worker.{}.packs", worker_id);
        info!(
            "Starting pack registration consumer for queue: {}",
            queue_name
        );

        let consumer = Arc::new(
            Consumer::new(
                &self.mq_connection,
                ConsumerConfig {
                    queue: queue_name.clone(),
                    tag: format!("worker-{}-packs", worker_id),
                    prefetch_count: 5,
                    auto_ack: false,
                    exclusive: false,
                },
            )
            .await
            .map_err(|e| Error::Internal(format!("Failed to create pack consumer: {}", e)))?,
        );

        let db_pool = self.db_pool.clone();
        let consumer_for_task = consumer.clone();
        let queue_name_for_log = queue_name.clone();
        let runtime_filter = self.runtime_filter.clone();
        let packs_base_dir = self.packs_base_dir.clone();
        let runtime_envs_dir = self.runtime_envs_dir.clone();
        let registration = self.registration.clone();
        let child_environment = self.child_environment.clone();
        let pack_transport = self.pack_transport.clone();

        let handle = tokio::spawn(async move {
            info!(
                "Pack consumer loop started for queue '{}'",
                queue_name_for_log
            );
            let result = consumer_for_task
                .consume_with_handler(move |envelope: MessageEnvelope<serde_json::Value>| {
                    let db_pool = db_pool.clone();
                    let runtime_filter = runtime_filter.clone();
                    let packs_base_dir = packs_base_dir.clone();
                    let runtime_envs_dir = runtime_envs_dir.clone();
                    let registration = registration.clone();
                    let child_environment = child_environment.clone();
                    let pack_transport = pack_transport.clone();

                    async move {
                        match envelope.message_type {
                            MessageType::PackRegistered => {
                                let payload: PackRegisteredPayload =
                                    serde_json::from_value(envelope.payload).map_err(|e| {
                                        MqError::Deserialization(format!(
                                            "Failed to parse PackRegistered payload: {}",
                                            e
                                        ))
                                    })?;
                                validate_mq_pack_ref(&payload.pack_ref, "PackRegistered")?;

                                info!(
                                    "Received pack.registered event for pack '{}' (version {})",
                                    payload.pack_ref, payload.version,
                                );

                                // Sync pack files from API if not on a shared volume
                                if pack_transport.transport_mode() != "volume" {
                                    match pack_transport
                                        .sync_release(
                                            &payload.pack_ref,
                                            payload.release_id,
                                            &payload.release_digest,
                                        )
                                        .await
                                    {
                                        Ok(_) => info!(
                                            "Pack '{}' synced via {} transport",
                                            payload.pack_ref,
                                            pack_transport.transport_mode(),
                                        ),
                                        Err(e) => warn!(
                                            "Failed to sync pack '{}': {}",
                                            payload.pack_ref, e,
                                        ),
                                    }
                                }

                                let filter_slice: Option<Vec<String>> = runtime_filter;
                                let filter_ref: Option<&[String]> = filter_slice.as_deref();

                                let filtered_runtime_names = filter_runtime_names_for_worker(
                                    &payload.runtime_names,
                                    filter_ref,
                                );

                                if !filtered_runtime_names.is_empty() {
                                    let verify_result =
                                        version_verify::verify_all_runtime_versions(
                                            &db_pool,
                                            Some(filtered_runtime_names.as_slice()),
                                            &child_environment,
                                        )
                                        .await;

                                    if !verify_result.errors.is_empty() {
                                        warn!(
                                            "Pack '{}' runtime verification had {} error(s): {:?}",
                                            payload.pack_ref,
                                            verify_result.errors.len(),
                                            verify_result.errors,
                                        );
                                    }

                                    refresh_runtime_version_capabilities_for_registration(
                                        &db_pool,
                                        filter_ref,
                                        &registration,
                                        &child_environment,
                                    )
                                    .await;
                                }

                                let pack_result =
                                    env_setup::setup_environments_for_registered_pack(
                                        &db_pool,
                                        worker_id,
                                        &payload,
                                        filter_ref,
                                        &packs_base_dir,
                                        &runtime_envs_dir,
                                        &child_environment,
                                    )
                                    .await;

                                if !pack_result.errors.is_empty() {
                                    warn!(
                                        "Pack '{}' environment setup had {} error(s): {:?}",
                                        pack_result.pack_ref,
                                        pack_result.errors.len(),
                                        pack_result.errors,
                                    );
                                } else if !pack_result.environments_created.is_empty() {
                                    info!(
                                        "Pack '{}' environments set up: {:?}",
                                        pack_result.pack_ref, pack_result.environments_created,
                                    );
                                }
                            }
                            MessageType::PackDeleted => {
                                let payload: PackDeletedPayload =
                                    serde_json::from_value(envelope.payload).map_err(|e| {
                                        MqError::Deserialization(format!(
                                            "Failed to parse PackDeleted payload: {}",
                                            e
                                        ))
                                    })?;
                                validate_mq_pack_ref(&payload.pack_ref, "PackDeleted")?;

                                let mut deletion_tx = db_pool
                                    .begin()
                                    .await
                                    .map_err(|error| MqError::Pool(error.to_string()))?;
                                PackRepository::acquire_mutation_lock(
                                    &mut deletion_tx,
                                    &payload.pack_ref,
                                )
                                .await
                                .map_err(|error| MqError::Pool(error.to_string()))?;
                                if let Some(current_pack) = PackRepository::find_by_ref(
                                    &mut *deletion_tx,
                                    &payload.pack_ref,
                                )
                                .await
                                .map_err(|error| MqError::Pool(error.to_string()))?
                                {
                                    warn!(
                                        deleted_pack_id = payload.pack_id,
                                        current_pack_id = current_pack.id,
                                        pack_ref = %payload.pack_ref,
                                        "Ignoring stale pack.deleted event after pack ref was reinstalled",
                                    );
                                    deletion_tx
                                        .commit()
                                        .await
                                        .map_err(|error| MqError::Pool(error.to_string()))?;
                                    return Ok(());
                                }

                                info!(
                                    "Received pack.deleted event for pack '{}'",
                                    payload.pack_ref,
                                );

                                // Clean up runtime environments for this pack
                                let recorded_paths = payload
                                    .runtime_environment_paths
                                    .iter()
                                    .map(|path| {
                                        let relative = std::path::Path::new(path);
                                        if relative.is_absolute() {
                                            return Err(MqError::InvalidMessage(
                                                "PackDeleted runtime environment paths must be relative"
                                                    .to_string(),
                                            ));
                                        }
                                        Ok(runtime_envs_dir.join(relative))
                                    })
                                    .collect::<std::result::Result<Vec<_>, MqError>>()?;
                                let removed = match purge_pack_runtime_environments(
                                    &runtime_envs_dir,
                                    &payload.pack_ref,
                                    &recorded_paths,
                                ) {
                                    Ok(removed) => removed,
                                    Err(error) => {
                                        deletion_tx.rollback().await.map_err(|rollback| {
                                            MqError::Pool(rollback.to_string())
                                        })?;
                                        tokio::time::sleep(RUNTIME_ENVIRONMENT_CLEANUP_RETRY_DELAY)
                                            .await;
                                        return Err(MqError::Cleanup(error.to_string()));
                                    }
                                };
                                if removed > 0 {
                                    info!(
                                        "Cleaned up runtime environments for pack '{}'",
                                        payload.pack_ref,
                                    );
                                }

                                // Remove local pack files
                                pack_transport
                                    .remove_pack(&payload.pack_ref)
                                    .await
                                    .map_err(|error| MqError::Cleanup(error.to_string()))?;
                                pack_transport
                                    .remove_pack_releases(
                                        &payload.pack_ref,
                                        &payload.release_digests,
                                    )
                                    .await
                                    .map_err(|error| MqError::Cleanup(error.to_string()))?;
                                info!("Pack '{}' removed locally", payload.pack_ref,);

                                deletion_tx
                                    .commit()
                                    .await
                                    .map_err(|error| MqError::Pool(error.to_string()))?;
                            }
                            other => {
                                warn!(
                                    "Unexpected message type {:?} on pack queue — skipping",
                                    other,
                                );
                            }
                        }

                        Ok(())
                    }
                })
                .await;

            match result {
                Ok(()) => info!(
                    "Pack consumer loop for queue '{}' ended",
                    queue_name_for_log
                ),
                Err(e) => error!(
                    "Pack consumer loop for queue '{}' failed: {}",
                    queue_name_for_log, e
                ),
            }
        });

        self.pack_consumer = Some(consumer);
        self.pack_consumer_handle = Some(handle);

        info!("Pack registration consumer initialized");

        Ok(())
    }

    /// Start consuming pack test requests from the executor's dispatch queue.
    ///
    /// Pack test suites run on the worker (which has the required interpreters
    /// and runtime environments) rather than on the API container. Each handled
    /// request runs the pack's tests, persists the result to `pack_test_execution`,
    /// and records the outcome on the owning `pack_install` record.
    async fn start_pack_test_consumer(&mut self) -> Result<()> {
        let worker_id = self
            .worker_id
            .ok_or_else(|| Error::Internal("Worker not registered".to_string()))?;

        let incarnation = self.registration.read().await.incarnation();
        let queue_name = format!("worker.{}.packtests", worker_id);
        info!("Starting pack test consumer for queue: {}", queue_name);

        let consumer = Arc::new(
            Consumer::new(
                &self.mq_connection,
                ConsumerConfig {
                    queue: queue_name.clone(),
                    tag: format!("worker-{}-packtests", worker_id),
                    prefetch_count: 1,
                    auto_ack: false,
                    exclusive: false,
                },
            )
            .await
            .map_err(|e| Error::Internal(format!("Failed to create pack test consumer: {}", e)))?,
        );

        let db_pool = self.db_pool.clone();
        let packs_base_dir = self.packs_base_dir.clone();
        let runtime_envs_dir = self.runtime_envs_dir.clone();
        let pack_transport = self.pack_transport.clone();
        let child_environment = self.child_environment.clone();
        let candidate_api_url = std::env::var("ATTUNE_API_URL")
            .unwrap_or_else(|_| {
                format!(
                    "http://{}:{}",
                    self.config.server.host, self.config.server.port
                )
            })
            .replace("://0.0.0.0", "://127.0.0.1")
            .replace("://[::]", "://127.0.0.1");

        let pack_test_tasks = self.pack_test_tasks.clone();
        let consumer_for_task = consumer.clone();
        let handle = tokio::spawn(async move {
            info!("Pack test consumer loop started for queue '{}'", queue_name);
            let result = consumer_for_task
                .clone()
                .consume_with_handler(
                    move |envelope: MessageEnvelope<
                        attune_common::mq::PackTestRequestedPayload,
                    >| {
                        let db_pool = db_pool.clone();
                        let packs_base_dir = packs_base_dir.clone();
                        let runtime_envs_dir = runtime_envs_dir.clone();
                        let pack_transport = pack_transport.clone();
                        let child_environment = child_environment.clone();
                        let candidate_api_url = candidate_api_url.clone();

                        let cancellation = CancellationToken::new();
                        own_pack_test_handler(&pack_test_tasks, cancellation.clone(), async move {
                            let payload = envelope.payload;
                            if let Err(e) = handle_pack_test(
                                &db_pool,
                                PackTestWorker {
                                    worker_id,
                                    incarnation,
                                    packs_base_dir: packs_base_dir.as_path(),
                                    runtime_envs_dir: runtime_envs_dir.as_path(),
                                    api_url: &candidate_api_url,
                                },
                                pack_transport.as_ref(),
                                &payload,
                                &child_environment,
                                cancellation,
                            )
                            .await
                            {
                                error!(
                                    "Failed to run pack tests for install {} ({}): {}",
                                    payload.pack_install_id, payload.pack_ref, e
                                );
                                // Record the failure so the API's install finalizer can react.
                                if let Err(mark_err) =
                                    mark_pack_install_failed(&db_pool, &payload, &e.to_string())
                                        .await
                                {
                                    error!(
                                        "Failed to record pack install {} failure: {}",
                                        payload.pack_install_id, mark_err
                                    );
                                }
                                return Err(format!("Failed to run pack tests: {}", e).into());
                            }
                            Ok(())
                        })
                    },
                )
                .await;

            match result {
                Ok(()) => info!("Pack test consumer loop for queue '{}' ended", queue_name),
                Err(e) => error!(
                    "Pack test consumer loop for queue '{}' failed: {}",
                    queue_name, e
                ),
            }
        });

        self.pack_test_consumer = Some(consumer);
        self.pack_test_consumer_handle = Some(handle);

        info!("Pack test consumer initialized");

        Ok(())
    }

    pub async fn stop(&mut self) -> Result<()> {
        info!("Stopping Worker Service - initiating graceful shutdown");

        if let Some(recorded) = &mut self.recorded_observation {
            abort_and_join(&mut recorded.renewal).await;
            if !matches!(
                tokio::time::timeout(Duration::from_secs(3), async {
                    recorded
                        .identity
                        .publish(&mut *self.db_pool.acquire().await?, None)
                        .await
                })
                .await,
                Ok(Ok(()))
            ) {
                warn!("Unable to withdraw the recorded worker observation");
            }
        }

        // Stop the only producer of execution tasks before taking ownership of
        // the JoinSet. Awaiting the consumer is the admission barrier, including
        // a handler currently waiting for a concurrency permit.
        self.execution_semaphore.close();
        abort_and_join(&mut self.consumer_handle).await;
        abort_and_join(&mut self.task_reaper_handle).await;
        abort_and_join(&mut self.pack_consumer_handle).await;
        abort_and_join(&mut self.pack_test_consumer_handle).await;
        // The consumer is joined, so no handler can be admitted after this
        // barrier. Keep candidate roots and leases owned through subprocess and
        // reader cleanup before any shared service resources are closed.
        self.pack_test_tasks.close();
        self.pack_test_tasks.wait().await;
        abort_and_join(&mut self.metadata_consumer_handle).await;

        // Cordon placement independently of active delivery ownership. Use an
        // invocation-specific marker so cleanup cannot clear an operator cordon.
        let cordon_reason = format!("Graceful shutdown {}", uuid::Uuid::new_v4());
        if let Err(error) = self
            .registration
            .read()
            .await
            .cordon_for_shutdown(&cordon_reason)
            .await
        {
            warn!(%error, "Failed to cordon worker; local execution admission is stopped");
        }

        let shutdown_timeout = self
            .config
            .worker
            .as_ref()
            .and_then(|w| w.shutdown_timeout)
            .unwrap_or(attune_common::config::DEFAULT_WORKER_SHUTDOWN_TIMEOUT_SECS);
        let mut tasks = self.in_flight_tasks.lock().await;
        let forced = drain_execution_tasks(
            &mut tasks,
            &self.cancel_tokens,
            Duration::from_secs(shutdown_timeout),
        )
        .await;
        drop(tasks);
        // Aborting an execution cancels its capture guard. Capture tasks own and
        // join their segmented uploaders; retain them until teardown completes.
        self.runtime_tasks.close();
        self.runtime_tasks.wait().await;
        self.executor.drain_log_delivery().await;
        self.cancel_tokens.lock().await.clear();
        self.pending_cancellations.lock().await.clear();

        // Cancellation requests remain effective throughout the drain. Neither
        // heartbeat shutdown nor deregistration may invalidate final delivery.
        abort_and_join(&mut self.cancel_consumer_handle).await;
        self.heartbeat.stop().await;
        let deregistered = {
            let reg = self.registration.read().await;
            let result = reg.deregister().await;
            if let Err(error) = &result {
                error!(%error, "Failed to deregister worker");
            }
            result
        };

        if let Err(error) = self
            .registration
            .read()
            .await
            .clear_shutdown_cordon(&cordon_reason)
            .await
        {
            warn!(%error, "Failed to clear owned shutdown cordon");
        }

        info!("Closing message queue connection...");
        if let Err(e) = self.mq_connection.close().await {
            warn!("Error closing message queue: {}", e);
        }

        // 5. Close database connection
        info!("Closing database connection...");
        self.db_pool.close().await;

        info!("Worker Service stopped");
        if forced {
            Err(Error::execution("Worker shutdown deadline exhausted; unfinished execution tasks were cancelled (remote log outcome may be unknown)"))
        } else {
            deregistered
        }
    }

    fn drain_completed_in_flight_tasks(tasks: &mut JoinSet<()>) -> usize {
        let mut drained = 0;
        while let Some(join_result) = tasks.try_join_next() {
            drained += 1;
            if let Err(e) = join_result {
                warn!("In-flight execution task ended with join error: {}", e);
            }
        }
        drained
    }

    fn start_task_reaper(&mut self) {
        let in_flight = self.in_flight_tasks.clone();
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                interval.tick().await;

                let drained = {
                    let mut tasks = in_flight.lock().await;
                    Self::drain_completed_in_flight_tasks(&mut tasks)
                };

                if drained > 0 {
                    debug!("Reaped {} completed in-flight execution task(s)", drained);
                }
            }
        });

        self.task_reaper_handle = Some(handle);
    }

    /// Start consuming execution.scheduled messages
    ///
    /// Spawns the consumer loop as a background task so that `start()` returns
    /// immediately, allowing the caller to set up signal handlers.
    ///
    /// Executions are spawned as concurrent background tasks, limited by the
    /// `execution_semaphore`. The consumer blocks when the concurrency limit is
    /// reached, providing natural backpressure via RabbitMQ.
    async fn start_execution_consumer(&mut self) -> Result<()> {
        let worker_id = self
            .worker_id
            .ok_or_else(|| Error::Internal("Worker not registered".to_string()))?;
        let local_registration = (worker_id, self.registration.read().await.incarnation());

        // Queue name for this worker (already created in setup_worker_infrastructure)
        let queue_name = format!("worker.{}.executions", worker_id);

        // Set prefetch slightly above max concurrent tasks to keep the pipeline filled
        let max_concurrent = self
            .config
            .worker
            .as_ref()
            .map(|w| w.max_concurrent_tasks)
            .unwrap_or(10);
        let prefetch_count = (max_concurrent as u16).saturating_add(2);

        info!(
            "Starting consumer for worker queue: {} (prefetch: {}, max_concurrent: {})",
            queue_name, prefetch_count, max_concurrent
        );

        // Create consumer
        let consumer = Consumer::new(
            &self.mq_connection,
            ConsumerConfig {
                queue: queue_name.clone(),
                tag: format!("worker-{}", worker_id),
                prefetch_count,
                auto_ack: false,
                exclusive: false,
            },
        )
        .await
        .map_err(|e| Error::Internal(format!("Failed to create consumer: {}", e)))?;
        let consumer = Arc::new(if let Some(recorded) = &mut self.recorded_observation {
            let (consumer, subscription) = consumer.with_subscription_observation();
            recorded.execution = Some(subscription);
            consumer
        } else {
            consumer
        });

        info!("Consumer created for queue: {}", queue_name);

        // Clone Arc references for the spawned task
        let executor = self.executor.clone();
        let publisher = self.publisher.clone();
        let db_pool = self.db_pool.clone();
        let consumer_for_task = consumer.clone();
        let queue_name_for_log = queue_name.clone();
        let semaphore = self.execution_semaphore.clone();
        let in_flight = self.in_flight_tasks.clone();
        let runtime_tasks = self.runtime_tasks.clone();
        let cancel_tokens = self.cancel_tokens.clone();
        let pending_cancellations = self.pending_cancellations.clone();
        let pack_transport = self.pack_transport.clone();

        // Spawn the consumer loop as a background task so start() can return
        let handle = tokio::spawn(async move {
            info!("Consumer loop started for queue '{}'", queue_name_for_log);
            let result = consumer_for_task
                .consume_with_handler(
                    move |envelope: MessageEnvelope<ExecutionScheduledPayload>| {
                        let executor = executor.clone();
                        let publisher = publisher.clone();
                        let db_pool = db_pool.clone();
                        let semaphore = semaphore.clone();
                        let in_flight = in_flight.clone();
                        let runtime_tasks = runtime_tasks.clone();
                        let cancel_tokens = cancel_tokens.clone();
                        let pending_cancellations = pending_cancellations.clone();
                        let pack_transport = pack_transport.clone();

                        async move {
                            let execution_id = envelope.payload.execution_id;

                            // Acquire a concurrency permit. This blocks if we're at the
                            // max concurrent execution limit, providing natural backpressure:
                            // the message won't be acked until we can actually start working,
                            // so RabbitMQ will stop delivering once prefetch is exhausted.
                            let permit = semaphore.clone().acquire_owned().await.map_err(|_| {
                                attune_common::mq::error::MqError::Channel(
                                    "Execution semaphore closed".to_string(),
                                )
                            })?;

                            info!(
                                "Acquired execution permit for execution {} ({} permits remaining)",
                                execution_id,
                                semaphore.available_permits()
                            );

                            // Create a cancellation token for this execution
                            let cancel_token = CancellationToken::new();
                            {
                                let mut tokens = cancel_tokens.lock().await;
                                if !register_execution_cancel_token(&mut tokens, execution_id, cancel_token.clone()) {
                                    info!(execution_id, "Ignoring duplicate delivery for an in-flight execution");
                                    return Ok(());
                                }
                            }
                            {
                                let pending = pending_cancellations.lock().await;
                                if pending.contains(&execution_id) {
                                    info!(
                                        "Execution {} already had a pending cancel request; cancelling immediately",
                                        execution_id
                                    );
                                    cancel_token.cancel();
                                }
                            }

                            // Spawn the actual execution as a background task so this
                            // handler returns immediately, acking the message and freeing
                            // the consumer loop to process the next delivery.
                            let mut tasks = in_flight.lock().await;
                            Self::drain_completed_in_flight_tasks(&mut tasks);
                            tasks.spawn(crate::runtime::process_executor::track_runtime_tasks(runtime_tasks, async move {
                                // The permit is moved into this task and will be released
                                // when the task completes (on drop).
                                let _permit = permit;

                                if let Err(e) = Self::handle_execution_scheduled(
                                    executor,
                                    publisher,
                                    db_pool,
                                    pack_transport,
                                    envelope,
                                    cancel_token,
                                    local_registration,
                                )
                                .await
                                {
                                    error!("Execution {} handler error: {}", execution_id, e);
                                }

                                // Remove the cancel token now that execution is done
                                let mut tokens = cancel_tokens.lock().await;
                                tokens.remove(&execution_id);
                                let mut pending = pending_cancellations.lock().await;
                                pending.remove(&execution_id);
                            }));

                            Ok(())
                        }
                    },
                )
                .await;

            match result {
                Ok(()) => info!("Consumer loop for queue '{}' ended", queue_name_for_log),
                Err(e) => error!(
                    "Consumer loop for queue '{}' failed: {}",
                    queue_name_for_log, e
                ),
            }
        });

        // Store consumer reference and task handle
        self.consumer = Some(consumer);
        self.consumer_handle = Some(handle);

        info!("Message queue consumer initialized");

        Ok(())
    }

    /// Handle execution.scheduled message
    async fn handle_execution_scheduled(
        executor: Arc<ActionExecutor>,
        publisher: Arc<Publisher>,
        db_pool: PgPool,
        pack_transport: Arc<dyn attune_common::pack_transport::PackFileTransport>,
        envelope: MessageEnvelope<ExecutionScheduledPayload>,
        cancel_token: CancellationToken,
        local_registration: (i64, uuid::Uuid),
    ) -> Result<()> {
        let received_at = std::time::Instant::now();
        let execution_id = envelope.payload.execution_id;
        let assignment = envelope.payload.recorded_assignment(local_registration)?;

        info!(
            "Processing execution.scheduled for execution: {}",
            execution_id
        );

        // Check if the execution was already cancelled before we started
        // (e.g. pre-running cancellation via the API).
        {
            let exec = ExecutionRepository::find_by_id(&db_pool, execution_id)
                .await?
                .ok_or_else(|| Error::not_found("execution", "id", execution_id.to_string()))?;
            if envelope.payload.release_id != exec.pack_release
                || envelope.payload.release_digest != exec.pack_release_digest
            {
                return Err(anyhow::anyhow!(
                    "Execution {} release identity in MQ does not match its durable snapshot",
                    execution_id
                )
                .into());
            }
            if matches!(
                exec.status,
                ExecutionStatus::Cancelled | ExecutionStatus::Canceling
            ) {
                info!(
                    "Execution {} already in {:?} state, skipping",
                    execution_id, exec.status
                );
                // The cancellation owner persists the terminal transition. Do not
                // announce Cancelled while the durable row is still Canceling.
                return Ok(());
            }
            let release_id = exec.pack_release.ok_or_else(|| {
                anyhow::anyhow!("Execution {} has no pinned pack release", execution_id)
            })?;
            let release_digest = exec.pack_release_digest.as_deref().ok_or_else(|| {
                anyhow::anyhow!(
                    "Execution {} has no pinned pack release digest",
                    execution_id
                )
            })?;
            let pack_ref = exec.action_ref.split('.').next().ok_or_else(|| {
                anyhow::anyhow!("Execution {} has invalid action ref", execution_id)
            })?;
            pack_transport
                .sync_release(pack_ref, release_id, release_digest)
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to materialize pinned release {} for execution {}: {}",
                        release_id,
                        execution_id,
                        error
                    )
                })?;
        }

        debug!(
            execution_id,
            phase = "release_materialization",
            elapsed_us = received_at.elapsed().as_micros() as u64,
            "Worker lifecycle phase"
        );
        let started = executor
            .start_execution(execution_id, assignment.as_ref())
            .await?;
        if let Err(error) =
            Self::publish_persisted_status_update(&publisher, &started.transition).await
        {
            error!("Failed to publish running status: {}", error);
        }

        // Publish only persisted terminal states. The normal path reuses UPDATE
        // RETURNING. An error without a committed transition cannot announce a
        // terminal state.
        let transition = match executor
            .execute_started_outcome(started, cancel_token)
            .await
        {
            Ok(outcome) => {
                if let Err(error) = outcome.result {
                    error!("Execution {} failed: {}", execution_id, error);
                }
                outcome.transition
            }
            Err(error) => {
                error!("Execution {} failed: {}", execution_id, error);
                return Err(error);
            }
        };

        let execution = &transition.execution;
        if !is_worker_terminal_status(execution.status) {
            return Err(Error::Internal(format!(
                "Execution {} has no persisted terminal state after execution ({:?})",
                execution_id, execution.status
            )));
        }

        let publication_started = std::time::Instant::now();
        if let Err(error) = Self::publish_persisted_status_update(&publisher, &transition).await {
            error!(
                "Failed to publish terminal status for execution {}: {}",
                execution_id, error
            );
        }
        if let Err(error) = Self::publish_completion_notification(&publisher, execution).await {
            error!(
                "Failed to publish completion notification for execution {}: {}",
                execution_id, error
            );
        }

        debug!(
            execution_id,
            phase = "terminal_publication",
            elapsed_us = publication_started.elapsed().as_micros() as u64,
            "Worker lifecycle phase"
        );
        debug!(
            execution_id,
            phase = "receipt_to_publication",
            elapsed_us = received_at.elapsed().as_micros() as u64,
            "Worker lifecycle phase"
        );

        Ok(())
    }

    /// Start consuming execution cancel requests from the per-worker cancel queue.
    async fn start_cancel_consumer(&mut self) -> Result<()> {
        let worker_id = self
            .worker_id
            .ok_or_else(|| Error::Internal("Worker not registered".to_string()))?;

        let queue_name = format!("worker.{}.cancel", worker_id);

        info!("Starting cancel consumer for queue: {}", queue_name);

        let consumer = Consumer::new(
            &self.mq_connection,
            ConsumerConfig {
                queue: queue_name.clone(),
                tag: format!("worker-{}-cancel", worker_id),
                prefetch_count: 10,
                auto_ack: false,
                exclusive: false,
            },
        )
        .await
        .map_err(|e| Error::Internal(format!("Failed to create cancel consumer: {}", e)))?;
        let consumer = Arc::new(if let Some(recorded) = &mut self.recorded_observation {
            let (consumer, subscription) = consumer.with_subscription_observation();
            recorded.cancellation = Some(subscription);
            consumer
        } else {
            consumer
        });

        let consumer_for_task = consumer.clone();
        let cancel_tokens = self.cancel_tokens.clone();
        let pending_cancellations = self.pending_cancellations.clone();
        let queue_name_for_log = queue_name.clone();

        let handle = tokio::spawn(async move {
            info!(
                "Cancel consumer loop started for queue '{}'",
                queue_name_for_log
            );
            let result = consumer_for_task
                .consume_with_handler(
                    move |envelope: MessageEnvelope<ExecutionCancelRequestedPayload>| {
                        let cancel_tokens = cancel_tokens.clone();
                        let pending_cancellations = pending_cancellations.clone();

                        async move {
                            let execution_id = envelope.payload.execution_id;
                            info!("Received cancel request for execution {}", execution_id);

                            {
                                let mut pending = pending_cancellations.lock().await;
                                pending.insert(execution_id);
                            }

                            let tokens = cancel_tokens.lock().await;
                            if let Some(token) = tokens.get(&execution_id) {
                                info!("Triggering cancellation for execution {}", execution_id);
                                token.cancel();
                            } else {
                                warn!(
                                    "No cancel token found for execution {} \
                                     (may have already completed or not yet started)",
                                    execution_id
                                );
                            }

                            Ok(())
                        }
                    },
                )
                .await;

            match result {
                Ok(()) => info!(
                    "Cancel consumer loop for queue '{}' ended",
                    queue_name_for_log
                ),
                Err(e) => error!(
                    "Cancel consumer loop for queue '{}' failed: {}",
                    queue_name_for_log, e
                ),
            }
        });

        self.cancel_consumer = Some(consumer);
        self.cancel_consumer_handle = Some(handle);

        info!("Cancel consumer initialized for queue: {}", queue_name);

        Ok(())
    }

    async fn start_metadata_invalidation_consumer(&mut self) -> Result<()> {
        let worker_id = self
            .worker_id
            .ok_or_else(|| Error::Internal("Worker not registered".to_string()))?;

        info!(
            "Starting metadata invalidation consumer for worker {}",
            worker_id
        );

        let mq_url = self
            .config
            .message_queue
            .as_ref()
            .ok_or_else(|| Error::Internal("Message queue configuration is required".to_string()))?
            .url
            .clone();
        let executor = self.executor.clone();
        let handle = tokio::spawn(async move {
            loop {
                match Connection::connect(&mq_url).await {
                    Ok(connection) => {
                        match connection
                            .create_ephemeral_topic_consumer(
                                "attune.metadata",
                                &[
                                    routing_keys::METADATA_ACTION_CHANGED,
                                    routing_keys::METADATA_RUNTIME_CHANGED,
                                    routing_keys::METADATA_PACK_CHANGED,
                                ],
                                &format!("worker-{}-metadata", worker_id),
                                32,
                            )
                            .await
                        {
                            Ok(consumer) => {
                                let executor = executor.clone();
                                let result = consumer
                                    .consume_once_with_handler(
                                        move |envelope: MessageEnvelope<serde_json::Value>| {
                                            let executor = executor.clone();
                                            async move {
                                                handle_metadata_invalidation(&executor, envelope)
                                                    .await
                                            }
                                        },
                                    )
                                    .await;

                                if let Err(error) = result {
                                    warn!(
                                        "Metadata invalidation consumer ended for worker {}: {}",
                                        worker_id, error
                                    );
                                }
                            }
                            Err(error) => warn!(
                                "Failed to create metadata invalidation consumer for worker {}: {}",
                                worker_id, error
                            ),
                        }
                    }
                    Err(error) => warn!(
                        "Failed to connect MQ for metadata invalidation consumer on worker {}: {}",
                        worker_id, error
                    ),
                }

                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });

        self.metadata_consumer_handle = Some(handle);

        info!(
            "Metadata invalidation consumer initialized for worker {}",
            worker_id
        );
        Ok(())
    }

    async fn publish_persisted_status_update(
        publisher: &Publisher,
        transition: &ExecutionTransition,
    ) -> Result<()> {
        let payload = execution_status_payload(
            &transition.execution,
            transition.previous_status,
            transition.execution.status,
        );
        let envelope = MessageEnvelope::new(MessageType::ExecutionStatusChanged, payload)
            .with_source("worker");
        publisher
            .publish_envelope(&envelope)
            .await
            .map_err(|error| {
                Error::Internal(format!("Failed to publish status update: {}", error))
            })?;
        Ok(())
    }

    /// Publish execution completion notification for queue management
    async fn publish_completion_notification(
        publisher: &Publisher,
        execution: &Execution,
    ) -> Result<()> {
        let execution_id = execution.id;
        let payload = execution_completion_payload(execution)?;

        let envelope =
            MessageEnvelope::new(MessageType::ExecutionCompleted, payload).with_source("worker");

        publisher.publish_envelope(&envelope).await.map_err(|e| {
            Error::Internal(format!("Failed to publish completion notification: {}", e))
        })?;

        info!(
            "Completion notification published for execution {}",
            execution_id
        );

        Ok(())
    }
}

fn register_execution_cancel_token(
    tokens: &mut HashMap<i64, CancellationToken>,
    execution_id: i64,
    token: CancellationToken,
) -> bool {
    if let std::collections::hash_map::Entry::Vacant(entry) = tokens.entry(execution_id) {
        entry.insert(token);
        true
    } else {
        false
    }
}

fn execution_status_payload(
    execution: &Execution,
    previous_status: ExecutionStatus,
    status: ExecutionStatus,
) -> ExecutionStatusChangedPayload {
    ExecutionStatusChangedPayload {
        execution_id: execution.id,
        action_ref: execution.action_ref.clone(),
        previous_status: format!("{:?}", previous_status).to_lowercase(),
        new_status: format!("{:?}", status).to_lowercase(),
        changed_at: Utc::now(),
    }
}

fn is_worker_terminal_status(status: ExecutionStatus) -> bool {
    matches!(
        status,
        ExecutionStatus::Completed
            | ExecutionStatus::Failed
            | ExecutionStatus::Timeout
            | ExecutionStatus::Cancelled
            | ExecutionStatus::Abandoned
    )
}

fn execution_completion_payload(execution: &Execution) -> Result<ExecutionCompletedPayload> {
    if !is_worker_terminal_status(execution.status) {
        return Err(Error::Internal(format!(
            "Execution {} is not terminal",
            execution.id
        )));
    }
    let action_id = execution.action.ok_or_else(|| {
        Error::Internal(format!(
            "Execution {} has no associated action",
            execution.id
        ))
    })?;
    Ok(ExecutionCompletedPayload {
        execution_id: execution.id,
        action_id,
        action_ref: execution.action_ref.clone(),
        status: format!("{:?}", execution.status),
        result: execution.result.clone(),
        completed_at: Utc::now(),
    })
}

fn validate_mq_pack_ref(pack_ref: &str, message_type: &str) -> std::result::Result<(), MqError> {
    RefValidator::validate_pack_ref(pack_ref).map_err(|error| {
        MqError::InvalidMessage(format!(
            "{message_type} payload contains invalid pack_ref '{pack_ref}': {error}"
        ))
    })
}

async fn handle_metadata_invalidation(
    executor: &ActionExecutor,
    envelope: MessageEnvelope<serde_json::Value>,
) -> std::result::Result<(), MqError> {
    match envelope.message_type {
        MessageType::ActionChanged => {
            let payload: ActionChangedPayload =
                serde_json::from_value(envelope.payload).map_err(|error| {
                    MqError::Deserialization(format!(
                        "Failed to parse ActionChanged payload: {}",
                        error
                    ))
                })?;
            validate_mq_pack_ref(&payload.pack_ref, "ActionChanged")?;
            debug!(
                entity = "action",
                operation = %payload.operation,
                action_id = payload.action_id,
                action_ref = %payload.action_ref,
                "Received metadata invalidation event"
            );
            executor
                .invalidate_action_cache(Some(payload.action_id), Some(payload.action_ref.as_str()))
                .await;
        }
        MessageType::RuntimeChanged => {
            let payload: RuntimeChangedPayload =
                serde_json::from_value(envelope.payload).map_err(|error| {
                    MqError::Deserialization(format!(
                        "Failed to parse RuntimeChanged payload: {}",
                        error
                    ))
                })?;
            if let Some(pack_ref) = payload.pack_ref.as_deref() {
                validate_mq_pack_ref(pack_ref, "RuntimeChanged")?;
            }
            debug!(
                entity = "runtime",
                operation = %payload.operation,
                runtime_id = payload.runtime_id,
                runtime_ref = %payload.runtime_ref,
                "Received metadata invalidation event"
            );
            executor
                .invalidate_runtime_cache(
                    Some(payload.runtime_id),
                    Some(payload.runtime_ref.as_str()),
                )
                .await;
        }
        MessageType::PackChanged => {
            let payload: PackChangedPayload =
                serde_json::from_value(envelope.payload).map_err(|error| {
                    MqError::Deserialization(format!(
                        "Failed to parse PackChanged payload: {}",
                        error
                    ))
                })?;
            validate_mq_pack_ref(&payload.pack_ref, "PackChanged")?;
            debug!(
                entity = "pack",
                operation = %payload.operation,
                pack_id = payload.pack_id,
                pack_ref = %payload.pack_ref,
                "Received metadata invalidation event"
            );
            env_setup::invalidate_pack_metadata_cache(Some(payload.pack_ref.as_str())).await;
        }
        _ => {}
    }
    Ok(())
}

struct PackTestCandidateCleanup {
    root: PathBuf,
}

fn cleanup_stale_pack_test_attempts(root: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let max_age = std::time::Duration::from_secs(
        attune_common::repositories::pack_install::PACK_INSTALL_ACTIVE_TTL_SECS as u64,
    );
    for entry in entries.flatten() {
        let path = entry.path();
        let is_attempt = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.parse::<i64>().is_ok());
        let is_stale_directory = std::fs::symlink_metadata(&path)
            .ok()
            .filter(|metadata| metadata.is_dir())
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if is_attempt && is_stale_directory {
            if let Err(error) = std::fs::remove_dir_all(&path) {
                tracing::warn!(path = %path.display(), %error, "Failed to remove stale pack test attempt data");
            }
        }
    }
}

fn pack_candidate_token_matches(expected_hash: &str, candidate_token: &str) -> bool {
    attune_common::auth::hash_integration_token(candidate_token) == expected_hash
}

impl Drop for PackTestCandidateCleanup {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.root) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %self.root.display(), %error, "Failed to remove pack test attempt data");
            }
        }
    }
}

/// Worker identity and locations for the candidate handler.
struct PackTestWorker<'a> {
    worker_id: i64,
    incarnation: uuid::Uuid,
    packs_base_dir: &'a std::path::Path,
    runtime_envs_dir: &'a std::path::Path,
    api_url: &'a str,
}

/// Run a pack's test suite on this worker and persist the outcome.
async fn handle_pack_test(
    db_pool: &PgPool,
    worker: PackTestWorker<'_>,
    pack_transport: &dyn attune_common::pack_transport::PackFileTransport,
    payload: &PackTestRequestedPayload,
    child_environment: &attune_common::child_process_environment::ChildProcessEnvironment,
    cancellation: CancellationToken,
) -> Result<()> {
    use attune_common::repositories::runtime_preparation::{
        RuntimePreparationRepository, ATTEMPT_SECONDS,
    };
    use attune_common::runtime_lifecycle::{PreparationScope, PREPARATION_TRIGGER};
    use attune_common::test_executor::{TestConfig, TestExecutor};
    use std::path::PathBuf;
    let PackTestWorker {
        worker_id,
        incarnation,
        packs_base_dir,
        runtime_envs_dir,
        api_url,
    } = worker;

    validate_mq_pack_ref(&payload.pack_ref, "PackTestRequested")?;

    let Some(install) = PackInstallRepository::new(db_pool.clone())
        .find_by_id(payload.pack_install_id)
        .await?
    else {
        warn!(
            pack_install_id = payload.pack_install_id,
            "Ignoring pack test for a missing install"
        );
        return Ok(());
    };
    if install.status != PackInstallStatus::Running.as_str()
        || install.assigned_worker_id != Some(worker_id)
    {
        if install.status != PackInstallStatus::Running.as_str()
            && install.trigger_reason != PREPARATION_TRIGGER
            && pack_transport.transport_mode() != "volume"
            && payload.candidate_path.is_some()
        {
            let _ = std::fs::remove_dir_all(
                runtime_envs_dir
                    .join(".pack-test-attempts")
                    .join(payload.pack_install_id.to_string()),
            );
        }
        info!(
            pack_install_id = payload.pack_install_id,
            status = %install.status,
            assigned_worker_id = ?install.assigned_worker_id,
            worker_id,
            "Ignoring stale or misrouted pack test delivery"
        );
        return Ok(());
    }
    if install.pack_ref != payload.pack_ref
        || install.pack_version != payload.pack_version
        || install.trigger_reason != payload.trigger_reason
    {
        mark_pack_install_failed(
            db_pool,
            payload,
            "Pack test delivery did not match its install record",
        )
        .await?;
        return Ok(());
    }
    let expects_candidate = install.candidate_access_token_hash.is_some();
    if expects_candidate != payload.candidate_path.is_some()
        || expects_candidate != payload.candidate_access_token.is_some()
    {
        mark_pack_install_failed(
            db_pool,
            payload,
            "Pack test delivery did not match the claimed candidate mode",
        )
        .await?;
        return Ok(());
    }

    if let (Some(expected_hash), Some(candidate_token)) = (
        install.candidate_access_token_hash.as_deref(),
        payload.candidate_access_token.as_deref(),
    ) {
        if !pack_candidate_token_matches(expected_hash, candidate_token) {
            warn!(
                pack_install_id = payload.pack_install_id,
                "Ignoring pack test delivery with an invalid candidate token"
            );
            return Ok(());
        }
    }

    let preparation = if install.trigger_reason == PREPARATION_TRIGGER {
        let scope = PreparationScope::open(runtime_envs_dir, child_environment)
            .map_err(|error| Error::validation(error.to_string()))?
            .ok_or_else(|| {
                Error::validation("Runtime preparation requires an admitted Bubblewrap scope")
            })?;
        let Some(attempt) = RuntimePreparationRepository::begin(
            db_pool,
            install.id,
            worker_id,
            incarnation,
            &scope,
        )
        .await?
        else {
            return Ok(());
        };
        Some((scope, attempt))
    } else {
        None
    };

    let _candidate_cleanup = payload
        .candidate_path
        .as_ref()
        .map(|_| PackTestCandidateCleanup {
            root: runtime_envs_dir
                .join(".pack-test-attempts")
                .join(payload.pack_install_id.to_string()),
        });

    info!(
        "Running pack tests for '{}' v{} (install {})",
        payload.pack_ref, payload.pack_version, payload.pack_install_id
    );

    let pack_dir = if payload.candidate_path.is_some() {
        match pack_transport
            .sync_pack_test_candidate(
                &payload.pack_ref,
                payload.pack_install_id,
                payload.candidate_access_token.as_deref(),
            )
            .await
        {
            Ok(path) => path,
            Err(e) => {
                mark_pack_install_failed(
                    db_pool,
                    payload,
                    &format!("Failed to sync candidate pack files before testing: {e}"),
                )
                .await?;
                return Ok(());
            }
        }
    } else {
        // Make sure the active pack files are present locally (API transport).
        if pack_transport.transport_mode() != "volume" {
            let release =
                attune_common::repositories::PackReleaseRepository::find_active_by_pack_ref(
                    db_pool,
                    &payload.pack_ref,
                )
                .await?;
            let Some(release) = release else {
                mark_pack_install_failed(db_pool, payload, "Pack has no active release").await?;
                return Ok(());
            };
            match pack_transport
                .sync_release(&payload.pack_ref, release.id, &release.digest)
                .await
            {
                Ok(_) => info!("Pack '{}' synced for testing", payload.pack_ref),
                Err(e) => {
                    mark_pack_install_failed(
                        db_pool,
                        payload,
                        &format!("Failed to sync pack files before testing: {e}"),
                    )
                    .await?;
                    return Ok(());
                }
            }
        }
        let release = attune_common::repositories::PackReleaseRepository::find_active_by_pack_ref(
            db_pool,
            &payload.pack_ref,
        )
        .await?
        .ok_or_else(|| Error::Internal("Pack has no active release".to_string()))?;
        attune_common::pack_transport::release_cache_path(
            packs_base_dir,
            &payload.pack_ref,
            &release.digest,
        )?
    };
    if let Some((scope, attempt)) = preparation {
        let build_cancellation = CancellationToken::new();
        let build = async {
            let ready = attempt
                .job
                .recipe
                .prepare_for_install(
                    &pack_dir,
                    attempt.job.target.clone(),
                    &attempt.release_digest,
                    &scope,
                    child_environment,
                    &build_cancellation,
                )
                .await
                .map_err(|error| Error::validation(error.to_string()))?;
            if build_cancellation.is_cancelled() {
                return Err(Error::validation("Runtime preparation cancelled"));
            }
            if scope.is_object_backed() {
                let token = payload.candidate_access_token.as_deref().ok_or_else(|| {
                    Error::validation("Missing runtime preparation attempt token")
                })?;
                tokio::select! {
                    biased;
                    _ = build_cancellation.cancelled() => Err(Error::validation("Runtime preparation cancelled")),
                    result = pack_transport.publish_prepared_runtime(install.id, token, &ready) => result,
                }
            } else {
                RuntimePreparationRepository::finish(
                    db_pool,
                    install.id,
                    worker_id,
                    incarnation,
                    &ready,
                )
                .await?;
                Ok(())
            }
        };
        tokio::pin!(build);
        let observe_cancellation = async {
            loop {
                if !RuntimePreparationRepository::is_running(
                    db_pool,
                    install.id,
                    worker_id,
                    incarnation,
                )
                .await?
                {
                    return Ok::<_, Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        };
        let interrupted = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(Error::validation("Runtime preparation cancelled")),
            result = observe_cancellation => result,
            _ = tokio::time::sleep(std::time::Duration::from_secs(ATTEMPT_SECONDS as u64)) => {
                Err(Error::validation("Runtime preparation timed out"))
            }
            result = &mut build => {
                return result;
            }
        };
        build_cancellation.cancel();
        // Keep the worker-owned candidate tree alive until the copy and any
        // running preparation commands have joined. No receipt is published.
        let _ = build.await;
        return interrupted;
    }

    let pack_yaml_path = pack_dir.join("pack.yaml");
    if !pack_yaml_path.exists() {
        mark_pack_install_failed(
            db_pool,
            payload,
            &format!(
                "pack.yaml not found for pack '{}' on worker",
                payload.pack_ref
            ),
        )
        .await?;
        return Ok(());
    }

    let pack_yaml_content = tokio::fs::read_to_string(&pack_yaml_path)
        .await
        .map_err(|e| {
            Error::Internal(format!(
                "Failed to read pack.yaml for '{}': {e}",
                payload.pack_ref
            ))
        })?;
    let pack_yaml: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&pack_yaml_content).map_err(|e| {
            Error::Internal(format!(
                "Failed to parse pack.yaml for '{}': {e}",
                payload.pack_ref
            ))
        })?;

    let Some(testing_config) = pack_yaml.get("testing") else {
        // No testing configuration on the worker side; treat as a successful
        // (no-op) run so installation is not blocked by missing config.
        mark_pack_install_succeeded(db_pool, payload, None, None).await?;
        return Ok(());
    };

    let test_config: TestConfig =
        serde_yaml_ng::from_value(testing_config.clone()).map_err(|e| {
            Error::Internal(format!(
                "Failed to parse test configuration for '{}': {e}",
                payload.pack_ref
            ))
        })?;
    if let Err(error) = test_config.validate_policy() {
        mark_pack_install_failed(db_pool, payload, &error.to_string()).await?;
        return Ok(());
    }

    if !test_config.enabled {
        mark_pack_install_succeeded(db_pool, payload, None, None).await?;
        return Ok(());
    }

    let (python_interpreter, _python_runtime_reader) = if test_config
        .runners
        .values()
        .any(|runner| matches!(runner.r#type.as_str(), "unittest" | "pytest"))
    {
        if payload.candidate_path.is_some() {
            let path = env_setup::prepare_python_candidate_test_runtime(
                db_pool,
                &pack_dir,
                runtime_envs_dir,
                payload.pack_install_id,
                child_environment,
            )
            .await?;
            (Some(path), None)
        } else {
            let (path, reader) = env_setup::prepare_python_test_runtime(
                db_pool,
                worker_id,
                &payload.pack_ref,
                packs_base_dir,
                &pack_dir,
                runtime_envs_dir,
                child_environment,
            )
            .await?;
            (Some(path), reader)
        }
    } else {
        (None, None)
    };

    let mut executor = TestExecutor::new(PathBuf::from(packs_base_dir))
        .with_cancellation(cancellation)
        .with_runtime_lifecycle(
            child_environment.clone(),
            PathBuf::from(runtime_envs_dir).join("lifecycle-generations"),
        );
    let candidate_lease = if test_config.candidate_api_effects {
        use attune_common::repositories::candidate_effect::CandidateEffectRepository;
        if payload.candidate_path.is_none() {
            return Err(Error::validation(
                "API-effect tests require a pinned candidate archive",
            ));
        }
        let lease = CandidateEffectRepository::open(
            db_pool,
            payload.pack_install_id,
            worker_id,
            payload
                .candidate_access_token
                .as_deref()
                .ok_or_else(|| Error::validation("Candidate archive token is missing"))?,
            &attune_common::repositories::candidate_effect::CandidateArchiveBinding {
                key: install
                    .candidate_object_key
                    .as_deref()
                    .ok_or_else(|| Error::validation("Candidate archive key is missing"))?,
                provider_version: install.candidate_provider_version.as_deref().ok_or_else(
                    || Error::validation("Candidate archive provider version is missing"),
                )?,
                digest: install
                    .candidate_digest
                    .as_deref()
                    .ok_or_else(|| Error::validation("Candidate archive digest is missing"))?,
            },
        )
        .await?;
        executor = executor.with_candidate_effects(
            attune_common::test_executor::CandidateTestEnvironment {
                url: format!(
                    "{}/api/v1/candidates/{}/effects",
                    api_url.trim_end_matches('/'),
                    lease.id
                ),
                token: lease.token.clone(),
            },
        );
        Some(lease)
    } else {
        None
    };
    let test_result = executor
        .execute_pack_tests_at_with_python_interpreter(
            &pack_dir,
            &payload.pack_ref,
            &payload.pack_version,
            &test_config,
            python_interpreter.as_deref(),
        )
        .await;
    // Explicit process/read barrier before revoking the lease or releasing
    // candidate roots. The handler itself remains owned by pack_test_tasks.
    executor.process_owner().shutdown().await;
    // Revoke before interpreting/persisting the result, including runner errors.
    if let Some(lease) = candidate_lease {
        attune_common::repositories::candidate_effect::CandidateEffectRepository::close(
            db_pool, lease.id,
        )
        .await?;
    }
    let result = match test_result {
        Ok(result) => result,
        Err(e) => {
            mark_pack_install_failed(db_pool, payload, &format!("Test execution failed: {e}"))
                .await?;
            return Ok(());
        }
    };

    let result_json = serde_json::to_value(&result)?;
    let passed = test_config.accepts_result(&result);

    // Persist the pack_test_execution row when the pack still exists.
    let test_execution_id = match (
        install.pack_id,
        PackRepository::find_by_ref(db_pool, &payload.pack_ref).await?,
    ) {
        (Some(expected_pack_id), Some(pack)) if pack.id == expected_pack_id => Some(
            PackTestRepository::new(db_pool.clone())
                .create(
                    pack.id,
                    &payload.pack_version,
                    &payload.trigger_reason,
                    &result,
                )
                .await?
                .id,
        ),
        _ => None,
    };

    if passed {
        mark_pack_install_succeeded(db_pool, payload, test_execution_id, Some(result_json)).await?;
    } else {
        let message = format!(
            "Pack tests did not pass ({}/{} passed)",
            result.passed, result.total_tests
        );
        let _ = PackInstallRepository::new(db_pool.clone())
            .finish_running(
                payload.pack_install_id,
                PackInstallStatus::Failed,
                test_execution_id,
                Some(result_json),
                Some(message),
            )
            .await?;
    }

    info!(
        "Pack tests for '{}' completed: status={} ({}/{} passed)",
        payload.pack_ref, result.status, result.passed, result.total_tests
    );

    Ok(())
}

/// Mark a pack install record as succeeded.
async fn mark_pack_install_succeeded(
    db_pool: &PgPool,
    payload: &PackTestRequestedPayload,
    test_execution_id: Option<i64>,
    test_result: Option<serde_json::Value>,
) -> Result<()> {
    let status = if payload.trigger_reason == "manual" {
        PackInstallStatus::Succeeded
    } else {
        PackInstallStatus::Activating
    };
    let _ = PackInstallRepository::new(db_pool.clone())
        .finish_running(
            payload.pack_install_id,
            status,
            test_execution_id,
            test_result,
            None,
        )
        .await?;
    Ok(())
}

/// Mark a pack install record as failed with an error message.
async fn mark_pack_install_failed(
    db_pool: &PgPool,
    payload: &PackTestRequestedPayload,
    message: &str,
) -> Result<()> {
    let _ = PackInstallRepository::new(db_pool.clone())
        .finish_running(
            payload.pack_install_id,
            PackInstallStatus::Failed,
            None,
            None,
            Some(message.to_string()),
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn caller_policy_metadata_preserves_native_runtime_selection() {
        use crate::runtime::ExecutionContext;
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("fixed-native-action");
        std::fs::copy("/bin/echo", &binary).unwrap();
        let config = serde_json::json!({"permitted_caller_env":["APP_REGION"]});
        let mut registry = RuntimeRegistry::new();
        // Use the startup classification with the real registration order. A
        // shell wrapper here would try to interpret the owned ELF and fail.
        if attune_common::execution_env::has_runtime_process_configuration(&config) {
            registry.register(Box::new(ProcessRuntime::new(
                "native".into(),
                serde_json::from_value(config).unwrap(),
                root.path().into(),
                root.path().join("envs"),
            )));
        }
        registry.register(Box::new(NativeRuntime::with_work_dir(root.path().into())));
        let mut context = ExecutionContext::test_context("test.native_policy".into(), None);
        context.code_path = Some(binary);
        context.runtime_name = Some("native".into());
        context
            .execution_env
            .insert("APP_REGION".into(), "west".into());
        let runtime = registry.get_runtime(&context).unwrap();
        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        assert_eq!(result.stdout.trim(), "");
        for config in [
            serde_json::json!({"permitted_caller_env":["APP_REGION"], "interpreter":{"binary":"python3"}}),
            serde_json::json!({"env_vars":{"PYTHONPATH":"operator/lib"}}),
        ] {
            assert!(attune_common::execution_env::has_runtime_process_configuration(&config));
        }
    }

    use attune_common::repositories::runtime::WorkerRepository;

    #[tokio::test]
    async fn aborted_pack_test_caller_keeps_handler_and_roots_owned_until_cleanup() {
        let tasks = tokio_util::task::TaskTracker::new();
        let cancellation = CancellationToken::new();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_path_buf();
        let (ready, readiness) = tokio::sync::oneshot::channel();
        let (release, cleanup) = tokio::sync::oneshot::channel();
        let token = cancellation.clone();
        let caller = tokio::spawn(own_pack_test_handler(
            &tasks,
            cancellation.clone(),
            async move {
                ready.send(()).unwrap();
                token.cancelled().await;
                // Model the awaited process/read cleanup barrier.
                cleanup.await.unwrap();
                root.close().unwrap();
                Ok(())
            },
        ));
        readiness.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert!(cancellation.is_cancelled());
        assert!(path.exists());
        assert!(!tasks.is_empty());
        release.send(()).unwrap();
        tasks.close();
        tokio::time::timeout(Duration::from_secs(5), tasks.wait())
            .await
            .unwrap();
        assert!(!path.exists());
    }

    fn persisted_execution(status: ExecutionStatus) -> Execution {
        serde_json::from_value(serde_json::json!({
            "id": 123,
            "action": 456,
            "action_ref": "core.echo",
            "status": status,
            "permission_set_refs": [],
            "retry_count": 0,
            "result": {"stdout": "[REDACTED]", "exit_code": 1},
            "created": "2026-11-04T12:00:00Z",
            "updated": "2026-11-04T12:00:01Z"
        }))
        .expect("persisted execution fixture")
    }

    #[test]
    fn terminal_messages_use_durable_status_and_protected_result() {
        for (status, completion_status, changed_status) in [
            (ExecutionStatus::Completed, "Completed", "completed"),
            (ExecutionStatus::Failed, "Failed", "failed"),
            (ExecutionStatus::Timeout, "Timeout", "timeout"),
            (ExecutionStatus::Cancelled, "Cancelled", "cancelled"),
            (ExecutionStatus::Abandoned, "Abandoned", "abandoned"),
        ] {
            let execution = persisted_execution(status);
            let completed = execution_completion_payload(&execution).unwrap();
            let changed =
                execution_status_payload(&execution, ExecutionStatus::Running, execution.status);
            assert_eq!(completed.status, completion_status);
            assert_eq!(changed.new_status, changed_status);
            assert_eq!(changed.previous_status, "running");
            assert_eq!(completed.result, execution.result);
            assert_eq!(completed.result.unwrap()["stdout"], "[REDACTED]");
            assert_eq!(completed.execution_id, execution.id);
            assert_eq!(changed.execution_id, execution.id);
            assert_eq!(completed.action_id, execution.action.unwrap());
        }
    }

    #[test]
    fn completion_rejects_unpersisted_terminal_state() {
        for status in [
            ExecutionStatus::Requested,
            ExecutionStatus::Scheduling,
            ExecutionStatus::Scheduled,
            ExecutionStatus::Running,
            ExecutionStatus::Canceling,
        ] {
            assert!(execution_completion_payload(&persisted_execution(status)).is_err());
        }
        let mut execution = persisted_execution(ExecutionStatus::Failed);
        execution.action = None;
        assert!(execution_completion_payload(&execution).is_err());
    }

    #[test]
    fn duplicate_delivery_preserves_the_original_cancellation_token() {
        let mut tokens = HashMap::new();
        let original = CancellationToken::new();
        let duplicate = CancellationToken::new();
        assert!(register_execution_cancel_token(
            &mut tokens,
            42,
            original.clone()
        ));
        assert!(!register_execution_cancel_token(
            &mut tokens,
            42,
            duplicate.clone()
        ));
        tokens.get(&42).unwrap().cancel();
        assert!(original.is_cancelled());
        assert!(!duplicate.is_cancelled());
    }

    #[test]
    fn test_queue_name_format() {
        let worker_id = 42;
        let queue_name = format!("worker.{}.executions", worker_id);
        assert_eq!(queue_name, "worker.42.executions");
    }

    #[tokio::test]
    async fn worker_rejects_bad_api_artifact_config_before_connecting() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "environment": "production",
            "security": {"enable_auth": false},
            "worker": {},
            "packs": {"transport": "volume"},
            "artifacts": {"transport": "api"}
        }))
        .unwrap();

        let error = match WorkerService::new(config).await {
            Ok(_) => panic!("worker startup should reject incomplete artifact API configuration"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("artifacts.transport is 'api'"));
    }

    #[test]
    fn test_status_string_conversion() {
        let status = ExecutionStatus::Running;
        let status_str = match status {
            ExecutionStatus::Running => "running",
            _ => "unknown",
        };
        assert_eq!(status_str, "running");
    }

    #[test]
    fn candidate_test_token_must_match_the_claimed_attempt() {
        let expected = attune_common::auth::hash_integration_token("attempt-secret");
        assert!(pack_candidate_token_matches(&expected, "attempt-secret"));
        assert!(!pack_candidate_token_matches(&expected, "different-secret"));
    }

    #[test]
    fn test_execution_completed_payload_structure() {
        let payload = ExecutionCompletedPayload {
            execution_id: 123,
            action_id: 456,
            action_ref: "test.action".to_string(),
            status: "Completed".to_string(),
            result: Some(serde_json::json!({"output": "test"})),
            completed_at: Utc::now(),
        };

        assert_eq!(payload.execution_id, 123);
        assert_eq!(payload.action_id, 456);
        assert_eq!(payload.action_ref, "test.action");
        assert_eq!(payload.status, "Completed");
        assert!(payload.result.is_some());
    }

    // Test removed - ExecutionStatusPayload struct doesn't exist
    // #[test]
    // fn test_execution_status_payload_structure() {
    //     ...
    // }

    #[test]
    fn test_execution_scheduled_payload_structure() {
        let mut payload = ExecutionScheduledPayload {
            execution_id: 111,
            action_ref: "core.test".to_string(),
            worker_id: 222,
            worker_instance: None,
            release_id: Some(333),
            release_digest: Some("a".repeat(64)),
            scheduled_attempt_updated_at: None,
            recorded_worker_boot: None,
        };

        assert_eq!(payload.execution_id, 111);
        assert_eq!(payload.action_ref, "core.test");
        assert_eq!(payload.worker_id, 222);

        let boot = uuid::Uuid::new_v4();
        let local = (222, boot);
        assert!(payload.recorded_assignment(local).unwrap().is_none());
        payload.recorded_worker_boot = Some(boot);
        assert!(payload.recorded_assignment(local).is_err());
        let scheduled_at = Utc::now();
        payload.scheduled_attempt_updated_at = Some(scheduled_at);
        let accepted = payload.recorded_assignment(local).unwrap().unwrap();
        assert!(accepted.recorded);
        assert_eq!(accepted.instance, boot);
        assert_eq!(accepted.scheduled_at, scheduled_at);
        assert!(payload.recorded_assignment((223, boot)).is_err());
        assert!(payload
            .recorded_assignment((222, uuid::Uuid::new_v4()))
            .is_err());
    }

    #[test]
    fn test_status_format_for_completion() {
        let status = ExecutionStatus::Completed;
        let status_str = format!("{:?}", status);
        assert_eq!(status_str, "Completed");

        let status = ExecutionStatus::Failed;
        let status_str = format!("{:?}", status);
        assert_eq!(status_str, "Failed");

        let status = ExecutionStatus::Timeout;
        let status_str = format!("{:?}", status);
        assert_eq!(status_str, "Timeout");

        let status = ExecutionStatus::Cancelled;
        let status_str = format!("{:?}", status);
        assert_eq!(status_str, "Cancelled");
    }

    #[test]
    fn test_runtime_name_filtering_respects_worker_capabilities() {
        let worker_filter = vec!["python".to_string()];
        let runtime_names = vec![
            "python".to_string(),
            "node".to_string(),
            "python3".to_string(),
        ];

        let filtered = filter_runtime_names_for_worker(&runtime_names, Some(&worker_filter));

        assert_eq!(filtered, vec!["python".to_string(), "python3".to_string()]);
    }

    #[test]
    fn test_mq_pack_ref_validation_rejects_path_input() {
        assert!(validate_mq_pack_ref("valid_pack", "PackRegistered").is_ok());
        assert!(validate_mq_pack_ref("org.pack", "PackRegistered").is_err());
        assert!(validate_mq_pack_ref("../escape", "PackRegistered").is_err());
        assert!(validate_mq_pack_ref("pack/name", "PackDeleted").is_err());
    }

    #[tokio::test]
    async fn shutdown_registration_incarnation_barrier_preserves_replacement() {
        use attune_common::repositories::FindById;
        use attune_common::test_database::TestDatabase;
        let mut config = Config::load_from_file(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config.test.yaml"
        ))
        .unwrap();
        config.worker = Some(
            serde_json::from_value(serde_json::json!({
                "name": format!("incarnation-{}", uuid::Uuid::new_v4())
            }))
            .unwrap(),
        );
        let database = TestDatabase::create(&config.database)
            .await
            .unwrap()
            .with_cleanup_on_drop();
        let pool = database.pool().clone();
        let mut a = WorkerRegistration::new(pool.clone(), &config);
        let id = a.register().await.unwrap();
        let (draining_tx, draining_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let old = tokio::spawn(async move {
            a.cordon_for_shutdown("A drain").await.unwrap();
            let mut tasks = JoinSet::new();
            tasks.spawn(async move {
                release_rx.await.unwrap();
            });
            draining_tx.send(()).unwrap();
            assert!(
                !drain_execution_tasks(
                    &mut tasks,
                    &Mutex::new(HashMap::new()),
                    Duration::from_secs(30)
                )
                .await
            );
            // Both the late drain entry and its final maintenance are stale.
            a.cordon_for_shutdown("late A").await.unwrap();
            a.add_capability("stale".into(), serde_json::json!(true));
            a.update_capabilities().await.unwrap();
            a.update_heartbeat().await.unwrap();
            a.deregister().await.unwrap();
            a.clear_shutdown_cordon("A drain").await.unwrap();
        });
        draining_rx.await.unwrap();
        let mut b = WorkerRegistration::new(pool.clone(), &config);
        assert_eq!(b.register().await.unwrap(), id);
        // Restart must not silently remove the pre-existing cordon.
        assert_eq!(
            WorkerRepository::get_by_id(&pool, id)
                .await
                .unwrap()
                .cordon_reason
                .as_deref(),
            Some("A drain")
        );
        b.add_capability("replacement".into(), serde_json::json!(true));
        b.update_capabilities().await.unwrap();
        b.update_heartbeat().await.unwrap();
        WorkerRepository::set_cordoned(&pool, id, true, Some("B maintenance".into()), None)
            .await
            .unwrap();
        let before = WorkerRepository::get_by_id(&pool, id).await.unwrap();
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), old)
            .await
            .unwrap()
            .unwrap();
        let after = WorkerRepository::get_by_id(&pool, id).await.unwrap();
        assert_eq!(
            after.status,
            Some(attune_common::models::WorkerStatus::Active)
        );
        assert_eq!(after.meta, before.meta);
        assert_eq!(after.capabilities, before.capabilities);
        assert_eq!(after.last_heartbeat, before.last_heartbeat);
        assert_eq!(after.updated, before.updated);
        assert!(after.cordoned);
        assert_eq!(after.cordon_reason.as_deref(), Some("B maintenance"));
        // Matching ownership still permits ordinary maintenance and cleanup.
        b.deregister().await.unwrap();
        WorkerRepository::set_cordoned(&pool, id, false, None, None)
            .await
            .unwrap();
        b.cordon_for_shutdown("B drain").await.unwrap();
        b.clear_shutdown_cordon("B drain").await.unwrap();
        assert!(
            !WorkerRepository::get_by_id(&pool, id)
                .await
                .unwrap()
                .cordoned
        );
        database.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_admission_barrier_joins_blocked_producer() {
        let semaphore = Arc::new(Semaphore::new(0));
        let tasks = Arc::new(Mutex::new(JoinSet::new()));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let permits = semaphore.clone();
        let owned_tasks = tasks.clone();
        let mut producer = Some(tokio::spawn(async move {
            ready_tx.send(()).unwrap();
            if let Ok(permit) = permits.acquire_owned().await {
                owned_tasks.lock().await.spawn(async move {
                    drop(permit);
                });
            }
        }));
        ready_rx.await.unwrap();
        semaphore.close();
        abort_and_join(&mut producer).await;
        assert!(producer.is_none());
        assert!(semaphore.acquire().await.is_err());
        assert!(tasks.lock().await.is_empty());
    }

    #[tokio::test]
    async fn shutdown_forces_and_joins_unresponsive_task() {
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        struct Dropped(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let _guard = Dropped(Some(dropped_tx));
            ready_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready_rx.await.unwrap();
        let token = CancellationToken::new();
        let tokens = Mutex::new(HashMap::from([(1, token.clone())]));
        assert!(tokio::time::timeout(
            Duration::from_secs(1),
            drain_execution_tasks(&mut tasks, &tokens, Duration::from_millis(20))
        )
        .await
        .unwrap());
        assert!(token.is_cancelled());
        assert!(tasks.is_empty());
        dropped_rx.await.unwrap();
    }

    #[tokio::test]
    async fn test_drain_completed_in_flight_tasks_only_reaps_finished_entries() {
        let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut tasks = JoinSet::new();
        tasks.spawn(async {
            completed_tx.send(()).unwrap();
        });
        tasks.spawn(async {
            release_rx.await.unwrap();
        });

        completed_rx.await.unwrap();

        let drained = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let drained = WorkerService::drain_completed_in_flight_tasks(&mut tasks);
                if drained > 0 {
                    break drained;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("completed task was not ready to reap");
        assert_eq!(drained, 1);
        assert_eq!(tasks.len(), 1);

        release_tx.send(()).unwrap();
        let remaining = tasks.join_next().await;
        assert!(remaining.unwrap().is_ok());
        assert_eq!(tasks.len(), 0);
    }
}
