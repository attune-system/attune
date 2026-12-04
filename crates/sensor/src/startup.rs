use crate::service::SensorService;
use anyhow::{Context, Result};
use attune_common::agent_runtime_detection::DetectedRuntime;
use attune_common::config::{Config, SensorConfig};
use tokio_util::sync::CancellationToken;
use tracing::info;

#[cfg(unix)]
use tokio::signal::unix::{signal, SignalKind};

pub fn set_config_path(config_path: Option<&str>) {
    if let Some(config_path) = config_path {
        std::env::set_var("ATTUNE_CONFIG", config_path);
    }
}

pub fn apply_sensor_name_override(config: &mut Config, name: String) {
    if let Some(ref mut sensor_config) = config.sensor {
        sensor_config.worker_name = Some(name);
    } else {
        config.sensor = Some(SensorConfig {
            passthrough_env: Vec::new(),
            notifier_ws_url: None,
            allow_insecure_notifier_ws: false,
            insecure_artifact_http_origin: None,
            worker_name: Some(name),
            host: None,
            capabilities: None,
            labels: Default::default(),
            taints: Vec::new(),
            max_concurrent_sensors: None,
            heartbeat_interval: 30,
            poll_interval: 30,
            sensor_timeout: 30,
            shutdown_timeout: 30,
        });
    }
}

pub fn log_config_details(config: &Config) {
    info!("Configuration loaded successfully");
    info!("Environment: {}", config.environment);
    info!("Database: {}", mask_connection_url(&config.database.url));
    if let Some(ref mq_config) = config.message_queue {
        info!("Message Queue: {}", mask_connection_url(&mq_config.url));
    }
}

/// The service owns its bounded drain. Process exit must not wait again for
/// background filesystem calls that outlived their async deadlines.
pub fn run_with_sensor_runtime<T>(
    future: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(future);
    runtime.shutdown_background();
    result
}

pub async fn run_sensor_service(
    mut service: SensorService,
    detected_runtimes: Option<Vec<DetectedRuntime>>,
    ready_message: &str,
) -> Result<()> {
    if let Some(detected) = detected_runtimes {
        service = service.with_detected_runtimes(detected).await;
    }

    info!("Sensor Service initialized successfully");
    info!("Starting Sensor Service components...");

    #[cfg(unix)]
    let shutdown_signal = {
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;

        async move {
            tokio::select! {
                _ = sigint.recv() => info!("Received SIGINT signal"),
                _ = sigterm.recv() => info!("Received SIGTERM signal"),
            }
        }
    };

    #[cfg(windows)]
    let shutdown_signal = {
        let mut sigint = tokio::signal::windows::ctrl_c()?;
        async move {
            sigint.recv().await;
            info!("Received Ctrl+C / shutdown signal");
        }
    };

    let shutdown = CancellationToken::new();
    let mut startup = Box::pin(service.start_with_shutdown(shutdown.clone()));
    tokio::pin!(shutdown_signal);
    let started = tokio::select! {
        biased;
        _ = &mut shutdown_signal => {
            let (drain, deadline) = service.begin_drain();
            shutdown.cancel();
            // A possibly committed admission retains its exact fence and
            // uses this same budget while the service pool is still open.
            let (started, stopped) = tokio::join!(
                tokio::time::timeout_at(drain, &mut startup),
                service.drain_until(drain),
            );
            drop(startup);
            let finished = service.finish_shutdown(deadline).await;
            return started.context("Sensor startup did not finish before the shutdown deadline")?
                .and(stopped)
                .and(finished);
        }
        result = &mut startup => {
            if result.is_ok() {
                info!("{}", ready_message);
                shutdown_signal.await;
            }
            result
        }
    };
    shutdown.cancel();
    info!("Shutting down gracefully...");
    let stopped = service.stop().await;
    started.and(stopped)
}

/// Mask sensitive parts of connection strings for logging.
pub fn mask_connection_url(url: &str) -> String {
    let Some((scheme, remainder)) = url.split_once("://") else {
        return "<redacted connection URL>".to_string();
    };
    if scheme.is_empty()
        || !scheme.chars().enumerate().all(|(index, ch)| {
            ch.is_ascii_alphabetic() || index > 0 && "+-.0123456789".contains(ch)
        })
    {
        return "<redacted connection URL>".to_string();
    }

    let suffix_start = remainder.find(['?', '#']).unwrap_or(remainder.len());
    let without_suffix = &remainder[..suffix_start];
    let authority_end = without_suffix.find('/').unwrap_or(without_suffix.len());
    let authority = &without_suffix[..authority_end];
    let path = &without_suffix[authority_end..];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);

    if host.is_empty()
        || host.contains('@')
        || host.chars().any(char::is_whitespace)
        || path.chars().any(char::is_whitespace)
    {
        return "<redacted connection URL>".to_string();
    }

    format!("{scheme}://{host}{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensor_runtime_returns_with_a_blocked_filesystem_task() {
        use std::{sync::mpsc, time::Duration};

        let (unblock, blocked) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let process = std::thread::spawn(move || {
            let result = run_with_sensor_runtime(async {
                let (started, running) = tokio::sync::oneshot::channel();
                tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    let _ = blocked.recv();
                });
                running.await?;
                Ok(())
            });
            done.send(result).unwrap();
        });
        let result = finished.recv_timeout(Duration::from_secs(5));
        let _ = unblock.send(());
        process.join().unwrap();
        result
            .expect("blocked filesystem work kept the runtime alive")
            .unwrap();
    }

    #[test]
    fn connection_url_log_value_removes_credentials_query_and_fragment() {
        let url = "amqp://user:password@rabbitmq:5672/attune?heartbeat=10#secret";
        let masked = mask_connection_url(url);
        assert!(!masked.contains("user"));
        assert!(!masked.contains("password"));
        assert_eq!(masked, "amqp://rabbitmq:5672/attune");
    }

    #[test]
    fn connection_url_log_value_keeps_safe_host_and_path() {
        let url = "postgresql://localhost:5432/attune";
        assert_eq!(mask_connection_url(url), url);
    }

    #[test]
    fn connection_url_log_value_fails_closed() {
        assert_eq!(
            mask_connection_url("not a connection URL?password=secret"),
            "<redacted connection URL>"
        );
    }
}
