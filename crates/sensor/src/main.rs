//! Attune Sensor Service
//!
//! The Sensor Service monitors for trigger conditions and generates events.

use anyhow::Result;
use attune_common::{config::Config, observability};
use attune_sensor::startup::{
    log_config_details, run_sensor_service, run_with_sensor_runtime, set_config_path,
};
use clap::Parser;
use tracing::info;

#[derive(Parser, Debug)]
#[command(name = "attune-sensor")]
#[command(about = "Attune Sensor Service - Event monitoring and generation", long_about = None)]
struct Args {
    /// Path to configuration file
    #[arg(short, long)]
    config: Option<String>,

    /// Log level (trace, debug, info, warn, error)
    #[arg(short, long)]
    log_level: Option<String>,

    /// Run managed sensors using only the manager API.
    #[arg(long, conflicts_with = "config")]
    api_manager: bool,
}

fn main() -> Result<()> {
    attune_common::parent_process_protection::protect_service_parent()?;
    attune_common::workload_sandbox::reap_workload_orphans_as_pid1()?;
    run_with_sensor_runtime(run())
}

async fn run() -> Result<()> {
    attune_common::auth::install_crypto_provider();

    let args = Args::parse();
    if args.api_manager {
        return attune_sensor::manager_sensor::run_from_environment(
            None,
            args.log_level.as_deref(),
        )
        .await;
    }
    set_config_path(args.config.as_deref());

    let config = Config::load()?;
    config.validate()?;
    let tracing_init = observability::init_tracing_from_config(&config, args.log_level.as_deref())?;

    info!(
        level = %tracing_init.resolved.level_directive,
        level_source = tracing_init.resolved.level_source.as_str(),
        format = tracing_init.resolved.format.as_str(),
        initialized = tracing_init.initialized,
        "Tracing initialized"
    );
    info!("Starting Attune Sensor Service");
    info!("Version: {}", env!("CARGO_PKG_VERSION"));

    log_config_details(&config);
    let service = attune_sensor::service::SensorService::new(config).await?;
    run_sensor_service(service, None, "Attune Sensor Service is ready").await?;
    info!("Attune Sensor Service shutdown complete");

    Ok(())
}
