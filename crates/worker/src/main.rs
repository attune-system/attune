//! Attune Worker Service

use anyhow::Result;
use attune_common::{config::Config, observability};
use clap::Parser;
#[cfg(unix)]
use tokio::signal::unix::{signal, SignalKind};
use tracing::info;

use attune_worker::service::WorkerService;

#[derive(Parser, Debug)]
#[command(name = "attune-worker")]
#[command(about = "Attune Worker Service - Executes automation actions", long_about = None)]
struct Args {
    /// Path to configuration file
    #[arg(short, long)]
    config: Option<String>,

    /// Worker name (overrides config)
    #[arg(short, long)]
    name: Option<String>,

    /// Run pack tests and runtime preparation using only the manager API.
    #[arg(long, conflicts_with = "config")]
    api_pack_jobs: bool,

    /// Run actions, pack tests, and runtime preparation over the manager API.
    #[arg(long, conflicts_with_all = ["config", "api_pack_jobs"])]
    api_manager: bool,
}

fn main() -> Result<()> {
    attune_common::parent_process_protection::protect_service_parent()?;
    attune_common::workload_sandbox::reap_workload_orphans_as_pid1()?;
    run()
}

#[tokio::main]
async fn run() -> Result<()> {
    // Install HMAC-only JWT crypto provider (must be before any token operations)
    attune_common::auth::install_crypto_provider();

    let args = Args::parse();
    if args.api_pack_jobs || args.api_manager {
        return attune_worker::manager_pack_worker::run_from_environment(
            args.name,
            args.api_manager,
        )
        .await;
    }

    // Load configuration
    if let Some(ref config_path) = args.config {
        std::env::set_var("ATTUNE_CONFIG", config_path);
    }

    let mut config = Config::load()?;
    config.validate()?;
    let tracing_init = observability::init_tracing_from_config(&config, None)?;
    attune_common::config::set_app_default_execution_timeout_seconds(
        config.default_execution_timeout_seconds,
    );

    info!(
        level = %tracing_init.resolved.level_directive,
        level_source = tracing_init.resolved.level_source.as_str(),
        format = tracing_init.resolved.format.as_str(),
        initialized = tracing_init.initialized,
        "Tracing initialized"
    );
    info!("Starting Attune Worker Service");

    // Override worker name if provided via CLI
    if let Some(name) = args.name {
        if let Some(ref mut worker_config) = config.worker {
            worker_config.name = Some(name);
        } else {
            config.worker = Some(attune_common::config::WorkerConfig {
                log_delivery: Default::default(),
                passthrough_env: Vec::new(),
                name: Some(name),
                worker_type: None,
                runtime_id: None,
                host: None,
                port: None,
                capabilities: None,
                labels: Default::default(),
                taints: Vec::new(),
                max_concurrent_tasks: 10,
                heartbeat_interval: 30,
                task_timeout: 300,
                max_stdout_bytes: 10 * 1024 * 1024,
                max_stderr_bytes: 10 * 1024 * 1024,
                execution_log_retention_policy:
                    attune_common::models::enums::RetentionPolicyType::Days,
                execution_log_retention_limit: 7,
                shutdown_timeout: Some(attune_common::config::DEFAULT_WORKER_SHUTDOWN_TIMEOUT_SECS),
                stream_logs: true,
            });
        }
    }

    info!("Configuration loaded successfully");
    info!("Environment: {}", config.environment);

    // Initialize and run worker service
    let mut service = WorkerService::new(config).await?;

    info!("Attune Worker Service is ready");

    // Start the service
    service.start().await?;

    // Setup signal handlers for graceful shutdown
    #[cfg(unix)]
    {
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;

        tokio::select! {
            _ = sigint.recv() => {
                info!("Received SIGINT signal");
            }
            _ = sigterm.recv() => {
                info!("Received SIGTERM signal");
            }
        }
    }

    #[cfg(windows)]
    {
        let mut sigint = tokio::signal::windows::ctrl_c()?;
        sigint.recv().await;
        info!("Received Ctrl+C / shutdown signal");
    }

    info!("Shutting down gracefully...");

    // Stop the service and mark worker as inactive
    service.stop().await?;

    info!("Attune Worker Service shutdown complete");

    Ok(())
}
