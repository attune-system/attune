//! Attune Universal Sensor Agent.

use anyhow::Result;
use attune_common::{
    agent_bootstrap::{bootstrap_runtime_env, print_detect_only_report},
    child_process_environment::ChildProcessEnvironment,
    config::Config,
    observability,
};
use attune_sensor::startup::{
    apply_sensor_name_override, log_config_details, run_sensor_service, run_with_sensor_runtime,
    set_config_path,
};
use clap::Parser;
use tracing::info;

#[derive(Parser, Debug)]
#[command(name = "attune-sensor-agent")]
#[command(
    version,
    about = "Attune Universal Sensor Agent - Injected into runtime containers to auto-detect sensor runtimes"
)]
struct Args {
    /// Path to configuration file (optional)
    #[arg(short, long)]
    config: Option<String>,

    /// Sensor worker name override
    #[arg(short, long)]
    name: Option<String>,

    /// Run runtime detection, print results, and exit
    #[arg(long)]
    detect_only: bool,

    /// Run managed sensors using only the manager API.
    #[arg(long, conflicts_with_all = ["config", "detect_only"])]
    api_manager: bool,

    /// Check the local restricted PostgreSQL readiness signal and exit.
    #[arg(long)]
    check_database_ready: bool,
}

fn main() -> Result<()> {
    attune_common::parent_process_protection::protect_service_parent()?;
    attune_common::workload_sandbox::reap_workload_orphans_as_pid1()?;
    attune_common::auth::install_crypto_provider();

    let args = Args::parse();
    if args.check_database_ready {
        return attune_common::manager_db_client::check_database_ready().map_err(Into::into);
    }
    if args.api_manager {
        return run_with_sensor_runtime(attune_sensor::manager_sensor::run_from_environment(
            args.name, None,
        ));
    }

    // Safe: no async runtime or worker threads are running yet.
    std::env::set_var("ATTUNE_SENSOR_AGENT_MODE", "true");
    std::env::set_var("ATTUNE_SENSOR_AGENT_BINARY_NAME", "attune-sensor-agent");
    std::env::set_var(
        "ATTUNE_SENSOR_AGENT_BINARY_VERSION",
        env!("CARGO_PKG_VERSION"),
    );

    set_config_path(args.config.as_deref());

    if args.detect_only {
        let _ = observability::init_tracing(None, None)?;
        let config = if args.config.is_some() || std::env::var_os("ATTUNE_CONFIG").is_some() {
            Some(Config::load()?)
        } else {
            None
        };
        let passthrough = config
            .as_ref()
            .and_then(|config| config.sensor.as_ref())
            .map(|sensor| sensor.passthrough_env.clone())
            .unwrap_or_else(|| {
                std::env::var("ATTUNE__SENSOR__PASSTHROUGH_ENV")
                    .map(|value| value.split(',').map(str::to_string).collect())
                    .unwrap_or_default()
            });
        let runtime = tokio::runtime::Runtime::new()?;
        return runtime.block_on(async {
            // Detection-only runs have no artifact transport.
            let environment =
                ChildProcessEnvironment::capture_for_service(&passthrough, true).await?;
            let bootstrap = bootstrap_runtime_env("ATTUNE_SENSOR_RUNTIMES", &environment).await;
            print_detect_only_report("ATTUNE_SENSOR_RUNTIMES", &bootstrap, &environment).await;
            Ok(())
        });
    }

    let config = Config::load()?;
    config.validate()?;
    let tracing_init = observability::init_tracing_from_config(&config, None)?;

    info!(
        level = %tracing_init.resolved.level_directive,
        level_source = tracing_init.resolved.level_source.as_str(),
        format = tracing_init.resolved.format.as_str(),
        initialized = tracing_init.initialized,
        "Tracing initialized"
    );
    info!("Starting Attune Universal Sensor Agent");
    info!(
        "Agent binary: attune-sensor-agent {}",
        env!("CARGO_PKG_VERSION")
    );

    run_with_sensor_runtime(async_main(args.name, config))
}

/// Run the agent after configuring its process environment on the main thread.
async fn async_main(name: Option<String>, mut config: Config) -> Result<()> {
    if let Some(name) = name {
        apply_sensor_name_override(&mut config, name);
    }

    let child_environment = ChildProcessEnvironment::capture_for_service(
        config
            .sensor
            .as_ref()
            .map(|sensor| sensor.passthrough_env.as_slice())
            .unwrap_or(&[]),
        config.artifacts.transport == attune_common::artifact_transport::TransportMode::Api,
    )
    .await?;
    let agent_detected_runtimes =
        bootstrap_runtime_env("ATTUNE_SENSOR_RUNTIMES", &child_environment)
            .await
            .detected_runtimes;

    log_config_details(&config);
    let service = attune_sensor::service::SensorService::new_with_child_environment(
        config,
        child_environment,
    )
    .await?;
    run_sensor_service(
        service,
        agent_detected_runtimes,
        "Attune Sensor Agent is ready",
    )
    .await?;
    info!("Attune Sensor Agent shutdown complete");

    Ok(())
}
