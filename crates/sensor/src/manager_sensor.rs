//! Run managed sensors using only their admitted generation and the control API.
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::Duration,
};

use anyhow::{anyhow, Context, Result};
use attune_common::{
    artifact_transport::ValidatedRelativePath,
    child_process_environment::ChildProcessEnvironment,
    manager_control::{
        LogChannel, ManagerControlClient, ManagerEnrollment, ManagerSession, PackTransferScope,
        SensorLaunch, SensorProcessReport,
    },
    models::{Id, SensorWorkloadFence, WorkerRole},
    pack_transport::PackFileTransport,
    runtime_cache::{sha256_bytes, RuntimeCacheKey},
    runtime_detection::{normalize_runtime_name, probe_manager_catalog},
    runtime_lifecycle::{self, PreparedTarget, RuntimeSource},
    Error,
};
use chrono::Utc;
use futures::{FutureExt, StreamExt};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Child,
    sync::{watch, Mutex, Notify},
    task::JoinSet,
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use uuid::Uuid;

use crate::sensor_log::SegmentWriterCompletion;
use crate::sensor_manager::{
    apply_notifier_env, apply_runtime_env_vars, build_recipe_sensor_command, build_sensor_command,
    deliver_sensor_bootstrap, parse_sensor_token_expiry, resolve_sensor_script,
    sandbox_sensor_command, sensor_restart_backoff_delay, sensor_token_rotation_delay,
    spawn_sensor_process, terminate_sensor_child_with_grace, LegacyPreparation,
    RecipePreparationOwner, SensorManager, SensorPreparationCleanup, SensorProcessGroup,
    StoppedSensorCleanup,
};

type Session = watch::Receiver<Arc<ManagerSession>>;
const LEASE_TEARDOWN_RESERVE: Duration = Duration::from_secs(3);
const LEASE_REAP_RESERVE: Duration = Duration::from_secs(2);
const TERMINAL_RECEIPT_GRACE: Duration = Duration::from_secs(5);
const SETTLEMENT_RETRY_DELAY: Duration = Duration::from_millis(250);
const RETAINED_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Default)]
struct PendingTeardowns {
    sensors: Mutex<HashMap<Id, DeferredSensorTeardown>>,
    admissions: std::sync::Mutex<HashMap<Id, Uuid>>,
    spawned: std::sync::Mutex<HashSet<(Id, i64)>>,
    preparations: std::sync::Mutex<HashMap<Id, PendingPreparation>>,
    interrupted: std::sync::Mutex<Vec<(Id, DeferredSensorTeardown)>>,
    settlement_ready: Arc<Notify>,
    runtime_cleanup: StoppedSensorCleanup,
    settlement_failed: AtomicBool,
    log_drain_failed: Arc<AtomicBool>,
    shutdown_deadline: OnceLock<Instant>,
}

impl PendingTeardowns {
    fn mark_spawned(&self, fence: SensorWorkloadFence) {
        self.spawned
            .lock()
            .unwrap()
            .insert((fence.workload_id, fence.generation));
    }

    fn transfer_spawned_teardown(&self, fence: SensorWorkloadFence) {
        self.spawned
            .lock()
            .unwrap()
            .remove(&(fence.workload_id, fence.generation));
    }

    async fn has_pending_teardown(&self) -> bool {
        // Reconciliation moves interrupted ownership under this map's lock.
        let sensors = self.sensors.lock().await;
        !sensors.is_empty()
            || !self.admissions.lock().unwrap().is_empty()
            || !self.interrupted.lock().unwrap().is_empty()
            || !self.spawned.lock().unwrap().is_empty()
            || !self.preparations.lock().unwrap().is_empty()
    }

    async fn teardown_blocks_launch(&self, sensor: Id) -> bool {
        let sensors = self.sensors.lock().await;
        sensors.contains_key(&sensor)
            || self
                .interrupted
                .lock()
                .unwrap()
                .iter()
                .any(|(pending, _)| *pending == sensor)
            || self.preparations.lock().unwrap().contains_key(&sensor)
    }

    async fn prepare<F, Fut>(
        &self,
        sensor: Id,
        cancel: CancellationToken,
        prepare: F,
    ) -> runtime_lifecycle::Result<PreparedTarget>
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = runtime_lifecycle::Result<PreparedTarget>> + Send + 'static,
    {
        let owner = RecipePreparationOwner::new(cancel, self.runtime_cleanup.clone());
        self.preparations.lock().unwrap().insert(
            sensor,
            PendingPreparation {
                teardown: owner.cleanup(),
                settlement: None,
            },
        );
        let result = owner.run(prepare).await;
        if owner.has_confirmed_result() {
            self.preparations.lock().unwrap().remove(&sensor);
        }
        result
    }

    fn track_legacy_preparation(&self, sensor: Id) -> LegacyPreparation {
        let preparation = self.runtime_cleanup.track_preparation();
        self.preparations.lock().unwrap().insert(
            sensor,
            PendingPreparation {
                teardown: SensorPreparationCleanup::Legacy(preparation.0.clone()),
                settlement: None,
            },
        );
        preparation
    }

    fn finish_legacy_preparation(&self, sensor: Id, preparation: LegacyPreparation) {
        drop(preparation);
        let mut preparations = self.preparations.lock().unwrap();
        if preparations
            .get(&sensor)
            .is_some_and(|entry| entry.teardown.confirmed(&self.runtime_cleanup))
        {
            preparations.remove(&sensor);
        }
    }

    fn defer_preparation_settlement(&self, sensor: Id, settlement: SensorSettlement) -> bool {
        let mut preparations = self.preparations.lock().unwrap();
        let Some(preparation) = preparations.get_mut(&sensor) else {
            return false;
        };
        if preparation.teardown.confirmed(&self.runtime_cleanup) {
            preparations.remove(&sensor);
            return false;
        }
        preparation.settlement = Some(settlement);
        self.settlement_ready.notify_one();
        true
    }

    fn record_log_result(&self, result: std::result::Result<Result<()>, tokio::task::JoinError>) {
        record_log_result(
            &self.log_drain_failed,
            result
                .map_err(anyhow::Error::from)
                .and_then(|result| result),
        );
    }

    fn schedule_runtime_cleanup(&self, sensor: Id, target: PreparedTarget) {
        let failed = self.runtime_cleanup.failed.clone();
        self.runtime_cleanup.tasks.spawn(async move {
            if let Err(error) = target.cleanup().await {
                failed.store(true, Ordering::Release);
                warn!(sensor, %error, "Could not clean up the previous sensor runtime");
            }
        });
    }
}

fn record_log_result(failed: &AtomicBool, result: Result<()>) {
    if let Err(error) = result {
        failed.store(true, Ordering::Release);
        warn!(%error, "Managed sensor log drain did not finish");
    }
}

struct PendingPreparation {
    teardown: SensorPreparationCleanup,
    settlement: Option<SensorSettlement>,
}

struct DeferredSensorTeardown {
    process: Option<UnconfirmedSensorTeardown>,
    settlement: SensorSettlement,
    // The generation owns its first report. Dropping that task releases
    // ownership so a later sweep can retry the exact same settlement.
    initial_report: std::sync::Weak<()>,
}

#[derive(Clone, Copy)]
enum SensorSettlementOperation {
    Report(SensorProcessReport),
    Release,
}

#[derive(Clone, Copy)]
struct SensorSettlement {
    fence: SensorWorkloadFence,
    operation: SensorSettlementOperation,
    lease_expires: Instant,
    report_attempted: bool,
}

struct UnconfirmedSensorTeardown {
    child: Child,
    group: SensorProcessGroup,
    target: Option<PreparedTarget>,
    report: SensorProcessReport,
    output: JoinSet<Result<()>>,
    segment_writers: [SegmentWriterCompletion; 2],
    writers_closed: Option<CancellationToken>,
    log_deadline: Option<Instant>,
}

impl UnconfirmedSensorTeardown {
    async fn observe_exit(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_))) && self.group.observe_exit().await.is_ok()
    }

    fn join_segment_writers(&mut self, pending: &PendingTeardowns) -> CancellationToken {
        self.writers_closed
            .get_or_insert_with(|| {
                let closed = CancellationToken::new();
                let completion = closed.clone();
                let failed = pending.log_drain_failed.clone();
                let ready = pending.settlement_ready.clone();
                let [stdout, stderr] = std::mem::take(&mut self.segment_writers);
                let mut join = Box::pin(async move {
                    let (stdout, stderr) =
                        tokio::join!(stdout.abort_and_join(), stderr.abort_and_join());
                    record_log_result(&failed, stdout);
                    record_log_result(&failed, stderr);
                    completion.cancel();
                });
                if join.as_mut().now_or_never().is_none() {
                    pending.runtime_cleanup.tasks.spawn(async move {
                        join.await;
                        ready.notify_one();
                    });
                }
                closed
            })
            .clone()
    }
}

struct GenerationChild<'a> {
    teardowns: &'a PendingTeardowns,
    sensor: Id,
    fence: SensorWorkloadFence,
    lease: &'a watch::Receiver<Instant>,
    process: Option<UnconfirmedSensorTeardown>,
    confirmed: bool,
    owns_settlement: bool,
    release_unstarted: bool,
}

impl Drop for GenerationChild<'_> {
    fn drop(&mut self) {
        if !self.owns_settlement {
            return;
        }
        let process = self.process.take();
        let settlement = SensorSettlement {
            fence: self.fence,
            operation: if self.release_unstarted {
                SensorSettlementOperation::Release
            } else {
                SensorSettlementOperation::Report(
                    process
                        .as_ref()
                        .map_or(SensorProcessReport::Stopped, |process| process.report),
                )
            },
            lease_expires: *self.lease.borrow(),
            report_attempted: false,
        };
        if process.is_none() {
            if let Some(preparation) = self
                .teardowns
                .preparations
                .lock()
                .unwrap()
                .get_mut(&self.sensor)
            {
                preparation.settlement.get_or_insert(settlement);
                self.teardowns.settlement_ready.notify_one();
                return;
            }
        }
        // Cancellation transfers ownership. The next sweep still has to
        // confirm teardown and join the writers before sending a terminal report.
        self.teardowns.interrupted.lock().unwrap().push((
            self.sensor,
            DeferredSensorTeardown {
                settlement,
                process,
                initial_report: std::sync::Weak::new(),
            },
        ));
        self.teardowns.settlement_ready.notify_one();
    }
}

/// Keep the settlement in the map until it is acknowledged. A cancelled
/// request may already have committed, so its next attempt uses the same report.
async fn confirmed_sensor_settlement(
    pending: &PendingTeardowns,
    sensor: Id,
    shutdown_deadline: Option<Instant>,
) -> Result<Option<SensorSettlement>> {
    let mut sensors = pending.sensors.lock().await;
    let Some(teardown) = sensors.get_mut(&sensor) else {
        return Ok(None);
    };
    if teardown.initial_report.upgrade().is_some() {
        return Ok(None);
    }
    if let Some(process) = &mut teardown.process {
        let log_deadline = *process.log_deadline.get_or_insert_with(|| {
            (teardown.settlement.lease_expires - Duration::from_secs(1))
                .min(Instant::now() + Duration::from_secs(10))
        });
        let cutoff = shutdown_deadline
            .or_else(|| pending.shutdown_deadline.get().copied())
            .map_or(log_deadline, |deadline| {
                log_deadline.min(deadline - Duration::from_secs(2))
            });
        while let Some(result) = process.output.try_join_next() {
            pending.record_log_result(result);
        }
        if Instant::now() >= cutoff {
            process.output.abort_all();
        }
        if !process.observe_exit().await {
            return Err(anyhow!("Managed sensor teardown remains unconfirmed"));
        }
        while let Some(result) = process.output.try_join_next() {
            pending.record_log_result(result);
        }
        if !process.output.is_empty() {
            return Ok(None);
        }
        if !process.join_segment_writers(pending).is_cancelled() {
            return Ok(None);
        }
        if let Some(target) = process.target.take() {
            pending.schedule_runtime_cleanup(sensor, target);
        }
        teardown.process = None;
    }
    Ok(Some(teardown.settlement))
}

async fn reconcile_retained_teardowns<F>(
    pending: &PendingTeardowns,
    settle: impl Fn(SensorWorkloadFence, SensorSettlementOperation) -> F,
    shutdown_deadline: Option<Instant>,
    stop_normal_sweep: Option<&CancellationToken>,
) where
    F: Future<Output = attune_common::Result<()>>,
{
    use futures::stream::FuturesUnordered;

    const MAX_REPORTS: usize = 4;
    let mut expired_in_flight = 0;
    let mut reports = FuturesUnordered::new();
    let mut in_flight = HashSet::new();
    let mut retry_at = HashMap::new();
    let settle = &settle;
    loop {
        if stop_normal_sweep.is_some_and(CancellationToken::is_cancelled)
            || shutdown_deadline.is_some_and(|deadline| Instant::now() >= deadline)
        {
            return;
        }
        retry_at.retain(|_, until| *until > Instant::now());
        let (ready, waiting_for_exit) =
            ready_sensor_settlements(pending, shutdown_deadline, stop_normal_sweep, |sensor| {
                in_flight.contains(&sensor) || retry_at.contains_key(&sensor)
            })
            .await;
        for (sensor, settlement) in ready {
            if reports.len() == MAX_REPORTS {
                break;
            }
            let expired = Instant::now() >= settlement.lease_expires;
            // Reserve capacity for a retained child that exits while the
            // sweep is checking receipts for older generations.
            if expired && expired_in_flight == MAX_REPORTS - 1 {
                continue;
            }
            expired_in_flight += usize::from(expired);
            in_flight.insert(sensor);
            reports.push(async move {
                let retry = settle_sensor(
                    pending,
                    sensor,
                    settlement,
                    settle,
                    shutdown_deadline,
                    stop_normal_sweep,
                )
                .await;
                (sensor, expired, retry)
            });
        }
        let next_retry = retry_at.values().copied().min();
        // A long-running sweep needs a cancellation owner or an absolute cutoff.
        let poll_exits =
            waiting_for_exit && (stop_normal_sweep.is_some() || shutdown_deadline.is_some());
        if reports.is_empty() && next_retry.is_none() && !poll_exits {
            return;
        }
        tokio::select! {
            biased;
            _ = async { if let Some(stop) = stop_normal_sweep { stop.cancelled().await } }, if stop_normal_sweep.is_some() => return,
            _ = tokio::time::sleep_until(shutdown_deadline.unwrap_or_else(Instant::now)), if shutdown_deadline.is_some() => return,
            Some((sensor, expired, retry)) = reports.next(), if !reports.is_empty() => {
                expired_in_flight -= usize::from(expired);
                in_flight.remove(&sensor);
                if retry {
                    retry_at.insert(sensor, Instant::now() + SETTLEMENT_RETRY_DELAY);
                }
            },
            _ = tokio::time::sleep_until(next_retry.unwrap_or_else(Instant::now)), if next_retry.is_some() && reports.len() < MAX_REPORTS => {},
            // A retained child can exit without a log writer to wake this sweep.
            _ = tokio::time::sleep(RETAINED_EXIT_POLL_INTERVAL), if poll_exits && reports.len() < MAX_REPORTS => {},
            _ = pending.settlement_ready.notified(), if reports.len() < MAX_REPORTS => {},
        }
    }
}

async fn ready_sensor_settlements(
    pending: &PendingTeardowns,
    shutdown_deadline: Option<Instant>,
    stop_normal_sweep: Option<&CancellationToken>,
    temporarily_deferred: impl Fn(Id) -> bool,
) -> (Vec<(Id, SensorSettlement)>, bool) {
    let (sensors, waiting_for_exit) = {
        let mut sensors = pending.sensors.lock().await;
        for (sensor, mut teardown) in std::mem::take(&mut *pending.interrupted.lock().unwrap()) {
            if let Some(process) = &mut teardown.process {
                process.group.force_stop(Some(&mut process.child));
            }
            pending.transfer_spawned_teardown(teardown.settlement.fence);
            sensors.insert(sensor, teardown);
        }
        let mut waiting_for_preparation = false;
        pending
            .preparations
            .lock()
            .unwrap()
            .retain(|sensor, preparation| {
                if preparation.settlement.is_none() {
                    return true;
                }
                if !preparation.teardown.confirmed(&pending.runtime_cleanup) {
                    waiting_for_preparation = true;
                    return true;
                }
                if let Some(settlement) = preparation.settlement.take() {
                    sensors.insert(
                        *sensor,
                        DeferredSensorTeardown {
                            process: None,
                            settlement,
                            initial_report: std::sync::Weak::new(),
                        },
                    );
                }
                false
            });
        let waiting_for_exit =
            waiting_for_preparation || sensors.values().any(|teardown| teardown.process.is_some());
        let candidates: Vec<_> = sensors
            .keys()
            .copied()
            .filter(|sensor| !temporarily_deferred(*sensor))
            .collect();
        (candidates, waiting_for_exit)
    };
    let mut confirmed = Vec::new();
    for sensor in sensors {
        if stop_normal_sweep.is_some_and(CancellationToken::is_cancelled) {
            break;
        }
        if let Ok(Some(teardown)) =
            confirmed_sensor_settlement(pending, sensor, shutdown_deadline).await
        {
            confirmed.push((sensor, teardown));
        }
    }
    let now = Instant::now();
    confirmed.sort_unstable_by_key(|(_, settlement)| {
        (settlement.lease_expires <= now, settlement.lease_expires)
    });
    (confirmed, waiting_for_exit)
}

async fn settle_sensor<F>(
    pending: &PendingTeardowns,
    sensor: Id,
    settlement: SensorSettlement,
    settle: impl FnOnce(SensorWorkloadFence, SensorSettlementOperation) -> F,
    shutdown_deadline: Option<Instant>,
    stop_normal_sweep: Option<&CancellationToken>,
) -> bool
where
    F: Future<Output = attune_common::Result<()>>,
{
    let now = Instant::now();
    // The API checks the exact terminal receipt before requiring a
    // live workload for a first-time terminal mutation.
    let check_receipt = now >= settlement.lease_expires && settlement.report_attempted;
    let report_deadline = if matches!(settlement.operation, SensorSettlementOperation::Release) {
        // No child was spawned. Release is idempotent even after the lease
        // ends, and the API checks that the session owns this exact generation.
        (now + Duration::from_secs(1)).min(settlement.lease_expires + TERMINAL_RECEIPT_GRACE)
    } else if check_receipt {
        (now + Duration::from_secs(1)).min(settlement.lease_expires + TERMINAL_RECEIPT_GRACE)
    } else {
        (now + Duration::from_secs(3)).min(settlement.lease_expires)
    };
    let report_deadline = report_deadline.min(shutdown_deadline.unwrap_or(report_deadline));
    if shutdown_deadline.is_some_and(|deadline| now >= deadline) {
        return false;
    }
    if now < report_deadline {
        let report = async {
            if let Some(teardown) = pending.sensors.lock().await.get_mut(&sensor) {
                teardown.settlement.report_attempted = true;
            }
            tokio::time::timeout_at(
                report_deadline,
                settle(settlement.fence, settlement.operation),
            )
            .await
        };
        let result = match stop_normal_sweep {
            Some(stop) => stop.run_until_cancelled(report).await,
            None => Some(report.await),
        };
        match result {
            Some(Ok(Ok(()))) => {
                pending.sensors.lock().await.remove(&sensor);
                return false;
            }
            Some(Ok(Err(Error::RetryableTransport(error)))) => {
                warn!(sensor, %error, "Deferred sensor settlement will be retried");
                return true;
            }
            Some(Err(_)) => {
                warn!(sensor, "Deferred sensor settlement timed out");
                return true;
            }
            None => return false,
            Some(Ok(Err(error))) => {
                warn!(sensor, %error, "Deferred sensor settlement was rejected");
            }
        }
    }
    pending.sensors.lock().await.remove(&sensor);
    pending.settlement_failed.store(true, Ordering::Release);
    warn!(sensor, "Deferred sensor settlement was not acknowledged");
    false
}

async fn queue_sensor_settlement<F>(
    mut generation: GenerationChild<'_>,
    settlement: SensorSettlement,
    settle: impl FnOnce(SensorWorkloadFence, SensorSettlementOperation) -> F,
) where
    F: Future<Output = attune_common::Result<()>>,
{
    let pending = generation.teardowns;
    let sensor = generation.sensor;
    if pending.defer_preparation_settlement(sensor, settlement) {
        generation.owns_settlement = false;
        return;
    }
    let first_report = {
        let mut sensors = pending.sensors.lock().await;
        let mut process = generation.process.take();
        if generation.confirmed {
            if let Some(target) = process.take().and_then(|process| process.target) {
                pending.schedule_runtime_cleanup(sensor, target);
            }
        }
        let first_report = process.is_none().then(|| Arc::new(()));
        sensors.insert(
            sensor,
            DeferredSensorTeardown {
                process,
                settlement,
                initial_report: first_report
                    .as_ref()
                    .map(Arc::downgrade)
                    .unwrap_or_default(),
            },
        );
        generation.owns_settlement = false;
        first_report
    };
    pending.transfer_spawned_teardown(settlement.fence);
    if let Some(first_report) = first_report {
        // A first report must start even when all sweep slots are occupied.
        let retry = settle_sensor(
            pending,
            sensor,
            settlement,
            settle,
            pending.shutdown_deadline.get().copied(),
            None,
        )
        .await;
        if retry {
            let retry_at = Instant::now() + SETTLEMENT_RETRY_DELAY;
            tokio::time::sleep_until(
                retry_at.min(pending.shutdown_deadline.get().copied().unwrap_or(retry_at)),
            )
            .await;
        }
        drop(first_report);
    }
    pending.settlement_ready.notify_one();
}

async fn settle_teardowns_before_shutdown<F>(
    pending: &PendingTeardowns,
    settle: impl Fn(SensorWorkloadFence, SensorSettlementOperation) -> F,
    deadline: Instant,
) where
    F: Future<Output = attune_common::Result<()>>,
{
    loop {
        reconcile_retained_teardowns(pending, &settle, Some(deadline), None).await;
        if !pending.has_pending_teardown().await || Instant::now() >= deadline {
            return;
        }
        let next_pass = (Instant::now() + RETAINED_EXIT_POLL_INTERVAL).min(deadline);
        let _ = tokio::time::timeout_at(next_pass, pending.settlement_ready.notified()).await;
    }
}

async fn cancel_pending_admissions<F>(
    pending: &PendingTeardowns,
    cancel: impl Fn(Uuid) -> F,
    deadline: Instant,
) where
    F: Future<Output = attune_common::Result<()>>,
{
    let admissions: Vec<_> = pending
        .admissions
        .lock()
        .unwrap()
        .iter()
        .map(|(&sensor, &request)| (sensor, request))
        .collect();
    let cancel = &cancel;
    futures::stream::iter(admissions)
        .for_each_concurrent(4, |(sensor, request)| async move {
            loop {
                if Instant::now() >= deadline {
                    return;
                }
                match tokio::time::timeout_at(deadline, cancel(request)).await {
                    Ok(Ok(())) => {
                        pending.admissions.lock().unwrap().remove(&sensor);
                        pending.settlement_ready.notify_one();
                        return;
                    }
                    Ok(Err(Error::RetryableTransport(_))) => {
                        tokio::time::sleep_until(
                            (Instant::now() + Duration::from_millis(100)).min(deadline),
                        )
                        .await;
                    }
                    Ok(Err(error)) => {
                        warn!(sensor, %error, "Could not cancel unacknowledged sensor admission");
                        return;
                    }
                    Err(_) => return,
                }
            }
        })
        .await;
}

pub struct SensorManagerConfig {
    pub packs: PathBuf,
    pub runtimes: PathBuf,
    pub artifacts: PathBuf,
    pub environment: ChildProcessEnvironment,
    pub notifier: Option<String>,
}

pub async fn run_from_environment(name: Option<String>, log_level: Option<&str>) -> Result<()> {
    attune_common::observability::init_tracing(log_level, None)?;
    let env = |key: &'static str| std::env::var(key).with_context(|| format!("Missing {key}"));
    let database = attune_common::manager_db_client::ManagerDatabaseConfig::from_environment(
        WorkerRole::Sensor,
    )?;
    let api = ManagerControlClient::new(&env("ATTUNE_API_URL")?, false)?;
    let environment = ChildProcessEnvironment::capture_for_service(&[], true).await?;
    if !environment.uses_workload_sandbox() {
        return Err(anyhow!("API-only sensor managers require Bubblewrap"));
    }
    let local = SensorManagerConfig {
        packs: PathBuf::from(env("ATTUNE_PACKS_BASE_DIR")?),
        runtimes: PathBuf::from(env("ATTUNE_RUNTIME_ENVS_DIR")?),
        artifacts: PathBuf::from(env("ATTUNE_ARTIFACTS_DIR")?),
        environment,
        notifier: std::env::var("ATTUNE_NOTIFIER_WS_URL").ok(),
    };
    let enrollment = ManagerEnrollment {
        role: WorkerRole::Sensor,
        pool: env("ATTUNE_MANAGER_POOL")?,
        name: name.map(Ok).unwrap_or_else(|| env("ATTUNE_MANAGER_NAME"))?,
        instance: Uuid::new_v4(),
    };
    let credential = tokio::fs::read_to_string(env("ATTUNE_MANAGER_ENROLLMENT_FILE")?)
        .await
        .context("Could not read manager enrollment file")?;
    let session = api.enroll(credential.trim(), &enrollment).await?;
    drop(credential);
    let stop = CancellationToken::new();
    let signals = stop.clone();
    let signal_task = tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut term = signal(SignalKind::terminate())?;
            tokio::select! {
                _ = term.recv() => {},
                result = tokio::signal::ctrl_c() => result?,
            }
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await?;
        signals.cancel();
        Ok::<_, std::io::Error>(())
    });
    let result = run_with_database(api, session, local, stop, database).await;
    signal_task.abort();
    let _ = signal_task.await;
    result
}

pub async fn run(
    api: ManagerControlClient,
    session: ManagerSession,
    local: SensorManagerConfig,
    stop: CancellationToken,
) -> Result<()> {
    run_with_database(api, session, local, stop, None).await
}

async fn run_with_database(
    api: ManagerControlClient,
    session: ManagerSession,
    local: SensorManagerConfig,
    stop: CancellationToken,
    database: Option<attune_common::manager_db_client::ManagerDatabaseConfig>,
) -> Result<()> {
    if !local.environment.uses_workload_sandbox() {
        return Err(anyhow!("API-only sensor managers require Bubblewrap"));
    }
    for path in [&local.packs, &local.runtimes, &local.artifacts] {
        tokio::fs::create_dir_all(path).await?;
    }
    let local = Arc::new(local);
    let (sessions, session) = watch::channel(Arc::new(session));
    let session_stop = CancellationToken::new();
    let mut background = JoinSet::new();
    background.spawn(renew_session(
        api.clone(),
        sessions,
        session_stop.clone(),
        stop.clone(),
    ));
    if let Some(database) = database {
        background.spawn(database.run(api.clone(), session.clone(), stop.clone()));
    }
    let unconfirmed_teardown = Arc::new(PendingTeardowns::default());
    let reconcile_generations = async {
        let generations = async {
            let result = reconcile(&api, &session, local, &stop, &unconfirmed_teardown).await;
            stop.cancel();
            result
        };
        let (result, ()) = tokio::join!(
            generations,
            reconcile_pending_settlements(&api, &session, &stop, &unconfirmed_teardown),
        );
        result
    };
    let (result, deadline) = reconcile_until_shutdown(
        &stop,
        &unconfirmed_teardown.shutdown_deadline,
        reconcile_generations,
    )
    .await;
    stop.cancel();
    let settled = tokio::time::timeout_at(deadline, async {
        let api = &api;
        let session = &session;
        tokio::join!(
            cancel_pending_admissions(
                &unconfirmed_teardown,
                |request| async move {
                    let current = session.borrow().clone();
                    api.cancel_sensor_start(&current, request).await
                },
                deadline
            ),
            settle_teardowns_before_shutdown(
                &unconfirmed_teardown,
                |fence, operation| settle_generation(api, session, fence, operation),
                deadline,
            ),
        );
    })
    .await;
    session_stop.cancel();
    if settled.is_err() {
        result?;
        return Err(anyhow!(
            "Sensor settlements exceeded the manager shutdown deadline"
        ));
    }
    let joined = async {
        while let Some(result) = background.join_next().await {
            result?;
        }
        Ok::<_, tokio::task::JoinError>(())
    };
    match tokio::time::timeout_at(deadline, joined).await {
        Ok(joined) => joined?,
        Err(_) => {
            result?;
            return Err(anyhow!(
                "Sensor manager background tasks exceeded the shutdown deadline"
            ));
        }
    }
    unconfirmed_teardown.runtime_cleanup.tasks.close();
    if tokio::time::timeout_at(deadline, unconfirmed_teardown.runtime_cleanup.tasks.wait())
        .await
        .is_err()
    {
        result?;
        return Err(anyhow!(
            "Sensor manager shutdown reached its runtime cleanup deadline"
        ));
    }
    if unconfirmed_teardown.has_pending_teardown().await {
        result?;
        return Err(anyhow!(
            "Sensor manager shutdown has pending teardown or settlement"
        ));
    }
    let current = session.borrow().clone();
    match tokio::time::timeout_at(deadline, api.withdraw(&current)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => warn!(%error, "Sensor manager withdrawal failed"),
        Err(_) => {
            result?;
            return Err(anyhow!(
                "Sensor manager withdrawal exceeded the shutdown deadline"
            ));
        }
    }
    if unconfirmed_teardown
        .runtime_cleanup
        .failed
        .load(Ordering::Acquire)
    {
        result?;
        return Err(anyhow!(
            "Sensor manager shutdown could not clean up its runtime"
        ));
    }
    if unconfirmed_teardown
        .log_drain_failed
        .load(Ordering::Acquire)
    {
        result?;
        return Err(anyhow!(
            "Sensor manager shutdown has incomplete runtime logs"
        ));
    }
    if unconfirmed_teardown
        .settlement_failed
        .load(Ordering::Acquire)
    {
        result?;
        return Err(anyhow!(
            "Sensor manager shutdown has unacknowledged sensor settlements"
        ));
    }
    result
}

async fn reconcile_until_shutdown(
    stop: &CancellationToken,
    shutdown_deadline: &OnceLock<Instant>,
    reconciliation: impl Future<Output = Result<()>>,
) -> (Result<()>, Instant) {
    let duration = Duration::from_secs(5);
    tokio::pin!(reconciliation);
    tokio::select! {
        biased;
        _ = stop.cancelled() => {
            let deadline = *shutdown_deadline.get_or_init(|| Instant::now() + duration);
            let result = tokio::time::timeout_at(deadline, reconciliation)
                .await
                .context("Sensor generations exceeded the manager shutdown deadline")
                .and_then(|result| result);
            (result, deadline)
        }
        result = &mut reconciliation => (result, Instant::now() + duration),
    }
}

async fn wait_for_shutdown_phase(
    stop: &CancellationToken,
    deadline: &OnceLock<Instant>,
    reserve: Duration,
) {
    stop.cancelled().await;
    let deadline = *deadline.get_or_init(|| Instant::now() + Duration::from_secs(5));
    tokio::time::sleep_until(deadline - reserve).await;
}

async fn managed_termination_grace(
    stop: &CancellationToken,
    deadline: &OnceLock<Instant>,
    lease_expires: Instant,
) {
    tokio::select! {
        _ = wait_for_shutdown_phase(stop, deadline, Duration::from_secs(3)) => {}
        _ = tokio::time::sleep_until(lease_expires - LEASE_REAP_RESERVE) => {}
        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
    }
}

async fn renew_session(
    api: ManagerControlClient,
    sessions: watch::Sender<Arc<ManagerSession>>,
    stop: CancellationToken,
    generation_stop: CancellationToken,
) {
    let mut delay = Duration::from_secs(20);
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(delay) => {},
        }
        let current = sessions.borrow().clone();
        let result = tokio::select! {
            _ = stop.cancelled() => return,
            result = api.renew(&current) => result,
        };
        match result {
            Ok(next) => {
                sessions.send_replace(Arc::new(next));
                delay = Duration::from_secs(20);
            }
            Err(Error::RetryableTransport(_)) if current.expires_at > Utc::now() => {
                delay = Duration::from_secs(2);
            }
            Err(error) => {
                warn!(%error, "Sensor manager session lost");
                generation_stop.cancel();
                return;
            }
        }
    }
}

async fn reconcile(
    api: &ManagerControlClient,
    session: &Session,
    local: Arc<SensorManagerConfig>,
    stop: &CancellationToken,
    unconfirmed_teardown: &Arc<PendingTeardowns>,
) -> Result<()> {
    let mut tasks = JoinSet::new();
    let mut running = HashSet::new();
    let mut failures = HashMap::<Id, (i32, tokio::time::Instant)>::new();
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let result = reconcile_loop(
        api,
        session,
        &local,
        stop,
        unconfirmed_teardown,
        &mut tasks,
        &mut running,
        &mut failures,
        &mut tick,
    )
    .await;
    stop.cancel();
    let joined = async {
        while let Some(result) = tasks.join_next().await {
            result?;
        }
        Ok::<_, tokio::task::JoinError>(())
    };
    tokio::select! {
        biased;
        joined = joined => joined?,
        _ = wait_for_shutdown_phase(stop, &unconfirmed_teardown.shutdown_deadline, Duration::from_secs(1)) => {
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
            result?;
            return Err(anyhow!("Sensor generations exceeded their shutdown allowance"));
        }
    }
    result
}

async fn reconcile_pending_settlements(
    api: &ManagerControlClient,
    session: &Session,
    stop: &CancellationToken,
    pending: &PendingTeardowns,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            _ = pending.settlement_ready.notified() => {},
            _ = tick.tick() => {},
        }
        reconcile_retained_teardowns(
            pending,
            |fence, operation| settle_generation(api, session, fence, operation),
            None,
            Some(stop),
        )
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn reconcile_loop(
    api: &ManagerControlClient,
    session: &Session,
    local: &Arc<SensorManagerConfig>,
    stop: &CancellationToken,
    unconfirmed_teardown: &Arc<PendingTeardowns>,
    tasks: &mut JoinSet<(Id, bool)>,
    running: &mut HashSet<Id>,
    failures: &mut HashMap<Id, (i32, tokio::time::Instant)>,
    tick: &mut tokio::time::Interval,
) -> Result<()> {
    let mut refresh_at = tokio::time::Instant::now();
    let mut sequence = 1_i64;
    let mut registered = false;
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return Ok(()),
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                let (sensor, failed) = result?;
                running.remove(&sensor);
                if failed {
                    let count = failures.get(&sensor).map_or(1, |(count, _)| count.saturating_add(1));
                    failures.insert(sensor, (count, tokio::time::Instant::now() + sensor_restart_backoff_delay(count)));
                } else {
                    failures.remove(&sensor);
                }
            }
            _ = tick.tick() => {
                if stop.is_cancelled() {
                    return Ok(());
                }
                let current = session.borrow().clone();
                if tokio::time::Instant::now() >= refresh_at {
                    let refresh = async {
                        let catalog = api.runtime_catalog(&current, None).await?
                            .ok_or_else(|| Error::invalid_state("Missing runtime catalog"))?;
                        let report = probe_manager_catalog(&catalog, sequence, &local.environment, &local.runtimes, None, false).await?;
                        let current = session.borrow().clone();
                        api.report_runtime(&current, &report).await
                    };
                    let result = tokio::select! {
                        _ = stop.cancelled() => return Ok(()),
                        result = refresh => result,
                    };
                    match result {
                        Ok(_) => {
                            registered = true;
                            refresh_at = tokio::time::Instant::now() + Duration::from_secs(30);
                        }
                        Err(Error::PermissionDenied(error)) => return Err(Error::PermissionDenied(error).into()),
                        Err(error) => {
                            warn!(%error, "Could not refresh sensor runtime evidence");
                            refresh_at = tokio::time::Instant::now() + Duration::from_secs(2);
                        }
                    }
                    // A report may have committed before its response was lost.
                    sequence += 1;
                }
                let current = session.borrow().clone();
                if !registered {
                    continue;
                }
                let Some(available) = stop.run_until_cancelled(api.available_sensors(&current)).await else {
                    return Ok(());
                };
                let available = match available {
                    Ok(available) => available,
                    Err(Error::RetryableTransport(_)) => continue,
                    Err(error) => return Err(error.into()),
                };
                let now = tokio::time::Instant::now();
                for sensor in available {
                    if !failures.get(&sensor).is_some_and(|(_, until)| *until > now) && !running.contains(&sensor) {
                        if unconfirmed_teardown.teardown_blocks_launch(sensor).await {
                            continue;
                        }
                        running.insert(sensor);
                        let api = api.clone();
                        let session = session.clone();
                        let local = local.clone();
                        let stop = stop.child_token();
                        let unconfirmed_teardown = unconfirmed_teardown.clone();
                        tasks.spawn(async move {
                            if stop.is_cancelled() {
                                return (sensor, false);
                            }
                            let failed = match run_generation(&api, &session, &local, sensor, stop, &unconfirmed_teardown).await {
                                Ok(()) => false,
                                Err(error) => {
                                    warn!(sensor, %error, "Managed sensor generation failed");
                                    true
                                }
                            };
                            (sensor, failed)
                        });
                    }
                }
            }
        }
    }
}

async fn run_generation(
    api: &ManagerControlClient,
    session: &Session,
    local: &SensorManagerConfig,
    sensor: Id,
    stop: CancellationToken,
    unconfirmed_teardown: &PendingTeardowns,
) -> Result<()> {
    let request = *unconfirmed_teardown
        .admissions
        .lock()
        .unwrap()
        .entry(sensor)
        .or_insert_with(Uuid::new_v4);
    let current = session.borrow().clone();
    let mut admission_started = Instant::now();
    let admission = match api.start_sensor(&current, sensor, request).await {
        Err(Error::RetryableTransport(_)) => {
            let current = session.borrow().clone();
            admission_started = Instant::now();
            api.start_sensor(&current, sensor, request).await
        }
        result => result,
    };
    let launch = match admission {
        Ok(launch) => launch,
        Err(error) => {
            if !stop.is_cancelled() && !matches!(error, Error::RetryableTransport(_)) {
                unconfirmed_teardown
                    .admissions
                    .lock()
                    .unwrap()
                    .remove(&sensor);
            }
            return Err(error.into());
        }
    };
    let fence = launch.fence;
    let child_stop = stop.child_token();
    let mut lease_expires = lease_deadline(admission_started, launch.lease_remaining_ms);
    let (lease_deadlines, lease_cutoff) = watch::channel(lease_expires);
    let mut generation = GenerationChild {
        teardowns: unconfirmed_teardown,
        sensor,
        fence,
        lease: &lease_cutoff,
        process: None,
        confirmed: false,
        owns_settlement: true,
        release_unstarted: false,
    };
    unconfirmed_teardown
        .admissions
        .lock()
        .unwrap()
        .remove(&sensor);
    if lease_expires.saturating_duration_since(Instant::now()) <= LEASE_TEARDOWN_RESERVE
        && !stop.is_cancelled()
    {
        // Admission may replay an existing lease after a lost response. Renew
        // this exact fence to establish a fresh, conservatively timed window.
        let current = session.borrow().clone();
        let started = Instant::now();
        let renewed = stop
            .run_until_cancelled(tokio::time::timeout(
                Duration::from_secs(2),
                api.renew_sensor(&current, fence),
            ))
            .await;
        if let Some(Ok(Ok(lease))) = renewed {
            if let Some(remaining) = lease.remaining_ms {
                lease_expires = lease_deadline(started, remaining);
                lease_deadlines.send_replace(lease_expires);
            }
        }
    }
    if lease_expires.saturating_duration_since(Instant::now()) <= LEASE_TEARDOWN_RESERVE
        || stop.is_cancelled()
    {
        generation.release_unstarted = true;
        queue_sensor_settlement(
            generation,
            SensorSettlement {
                fence,
                operation: SensorSettlementOperation::Release,
                lease_expires,
                report_attempted: false,
            },
            |fence, operation| settle_generation(api, session, fence, operation),
        )
        .await;
        return Err(anyhow!(
            "Admitted sensor workload lease expired before launch"
        ));
    }
    let lease = async {
        loop {
            let stop_by = lease_expires - LEASE_TEARDOWN_RESERVE;
            if tokio::time::timeout_at(stop_by, tokio::time::sleep(Duration::from_secs(2)))
                .await
                .is_err()
            {
                return;
            }
            let current = session.borrow().clone();
            let started = Instant::now();
            let renewal = tokio::time::timeout_at(stop_by, api.renew_sensor(&current, fence)).await;
            match renewal {
                Ok(Ok(lease)) => match lease.remaining_ms {
                    Some(remaining) => {
                        lease_expires = lease_deadline(started, remaining);
                        lease_deadlines.send_replace(lease_expires);
                    }
                    None => return,
                },
                Ok(Err(Error::RetryableTransport(_))) if Instant::now() < stop_by => continue,
                _ => return,
            }
        }
    };
    let result = {
        let process = launch_sensor(
            api,
            session,
            local,
            launch,
            GenerationLifetime {
                stop: &child_stop,
                manager_stop: &stop,
                lease_cutoff: &lease_cutoff,
            },
            unconfirmed_teardown,
            &mut generation,
        );
        tokio::pin!(process, lease);
        tokio::select! {
            biased;
            _ = &mut lease => {
                child_stop.cancel();
                process.await
            }
            result = &mut process => result,
        }
    };
    let unconfirmed = generation.process.is_some() && !generation.confirmed;
    let report = generation.process.as_ref().map_or_else(
        || terminal_process_report(&result),
        |process| process.report,
    );
    queue_sensor_settlement(
        generation,
        SensorSettlement {
            fence,
            operation: SensorSettlementOperation::Report(report),
            lease_expires,
            report_attempted: false,
        },
        |fence, operation| settle_generation(api, session, fence, operation),
    )
    .await;
    if unconfirmed {
        // Terminal reports release the workload and must follow teardown.
        return result.and(Err(anyhow!("Managed sensor teardown remains unconfirmed")));
    }
    result
}

fn lease_deadline(request_started: Instant, remaining_ms: u64) -> Instant {
    request_started
        .checked_add(Duration::from_millis(remaining_ms))
        .unwrap_or(request_started)
}

fn terminal_process_report(result: &Result<()>) -> SensorProcessReport {
    match result {
        Ok(()) => SensorProcessReport::Stopped,
        Err(_) => SensorProcessReport::Failed { exit_code: None },
    }
}

async fn publish_process(
    api: &ManagerControlClient,
    session: &Session,
    fence: SensorWorkloadFence,
    report: SensorProcessReport,
) -> attune_common::Result<()> {
    let current = session.borrow().clone();
    match api.report_sensor_process(&current, fence, report).await {
        Err(Error::RetryableTransport(_)) => {
            let current = session.borrow().clone();
            api.report_sensor_process(&current, fence, report).await
        }
        result => result,
    }
}

async fn settle_generation(
    api: &ManagerControlClient,
    session: &Session,
    fence: SensorWorkloadFence,
    operation: SensorSettlementOperation,
) -> attune_common::Result<()> {
    let current = session.borrow().clone();
    match operation {
        SensorSettlementOperation::Report(report) => {
            api.report_sensor_process(&current, fence, report).await
        }
        SensorSettlementOperation::Release => api.release_sensor(&current, fence).await,
    }
}

struct GenerationLifetime<'a> {
    stop: &'a CancellationToken,
    manager_stop: &'a CancellationToken,
    lease_cutoff: &'a watch::Receiver<Instant>,
}

async fn launch_sensor(
    api: &ManagerControlClient,
    session: &Session,
    local: &SensorManagerConfig,
    launch: SensorLaunch,
    lifetime: GenerationLifetime<'_>,
    teardowns: &PendingTeardowns,
    generation: &mut GenerationChild<'_>,
) -> Result<()> {
    let GenerationLifetime {
        stop,
        manager_stop,
        lease_cutoff,
    } = lifetime;
    let executable = launch.executable;
    let sensor = executable.sensor;
    let release = executable.release;
    let pack_ref = sensor
        .pack_ref
        .as_deref()
        .ok_or_else(|| anyhow!("Missing sensor pack"))?;
    let packs = local
        .packs
        .to_str()
        .ok_or_else(|| anyhow!("Invalid manager pack directory"))?;
    let transfer = api.pack_transport(
        session.clone(),
        PackTransferScope::Sensor {
            workload: launch.fence.workload_id,
            generation: launch.fence.generation,
        },
        packs,
    );
    let pack_result = async {
        let pack = transfer
            .sync_release(pack_ref, release.id, &release.digest)
            .await?;
        if let Some(prepared) = &launch.prepared {
            transfer.sync_prepared_runtime(release.id, prepared).await?;
        }
        Ok::<_, Error>(pack)
    };
    let pack = tokio::select! {
        _ = stop.cancelled() => return Ok(()),
        result = pack_result => result?,
    };
    let runtime = executable.runtime;
    let environment = local.environment.clone().with_object_preparation(
        launch
            .prepared
            .as_ref()
            .is_some_and(|ready| ready.scope.is_object_backed()),
    );
    let runtime_name = normalize_runtime_name(&runtime.name);
    let is_native = runtime_name == "native";
    let version = launch.version.as_ref();
    let config = version
        .map(|version| version.parsed_execution_config())
        .unwrap_or_else(|| runtime.parsed_execution_config());
    let script = if config.lifecycle.is_some() {
        pack.join("sensors")
            .join(ValidatedRelativePath::new(&sensor.entrypoint)?.as_path())
    } else {
        attune_common::runtime_detection::require_legacy_sensor_runtime(
            &runtime.r#ref,
            version.map(|version| version.version.as_str()),
            &config,
            is_native,
            &environment,
        )?;
        resolve_sensor_script(&pack, &sensor.entrypoint)?
    };
    let config = match version {
        Some(version) => {
            let preparation = teardowns.track_legacy_preparation(sensor.id);
            let selected = tokio::select! {
                biased;
                _ = stop.cancelled() => return Ok(()),
                result = crate::sensor_worker_registration::select_sensor_version_interpreter(
                    version, config, &environment, &preparation.0,
                ) => result,
            };
            teardowns.finish_legacy_preparation(sensor.id, preparation);
            selected?
        }
        None => config,
    };
    let mut target = if let Some(recipe) = &config.lifecycle {
        let runtime_root = local.runtimes.clone();
        let recipe = recipe.clone();
        let recipe_pack = pack.clone();
        let recipe_script = script.clone();
        let recipe_environment = environment.clone();
        let installed = launch.prepared;
        let prepared = teardowns
            .prepare(sensor.id, stop.child_token(), move |cancel| async move {
                match installed {
                    Some(ready) => {
                        recipe
                            .open_installed_with_cancellation(
                                &ready,
                                &runtime_root,
                                &recipe_environment,
                                Some(&cancel),
                            )
                            .await
                    }
                    None => {
                        recipe
                            .prepare_with_cancellation(
                                &recipe_pack,
                                RuntimeSource::File(&recipe_script),
                                &runtime_root.join("lifecycle-generations"),
                                &recipe_environment,
                                Some(&cancel),
                            )
                            .await
                    }
                }
            })
            .await;
        match prepared {
            Ok(target) => Some(target),
            Err(runtime_lifecycle::Error::PreparationCancelled) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };
    let result = async {
        if let (Some(target), Some(version)) = (&target, &launch.version) {
            target.validate_selected_version(&version.version)?;
        }
        let env_dir = if let Some(target) = &target {
            target.generation.clone()
        } else {
            let dependency_digest = config.dependency_manifest_checksum(&pack).await?
                .unwrap_or_else(|| sha256_bytes(&[]));
            let cache = RuntimeCacheKey::for_sensor(&release.digest, &dependency_digest, &runtime_name,
                launch.version.as_ref().map_or("default", |version| &version.version), env!("CARGO_PKG_VERSION"), &config)?;
            let dir = cache.path(&local.runtimes);
            {
                let preparation = teardowns.track_legacy_preparation(sensor.id);
                tokio::select! {
                    _ = stop.cancelled() => return Ok(()),
                    result = SensorManager::ensure_runtime_environment(&environment, &config, &pack, &local.runtimes, &cache, pack_ref, &preparation.0) => result?,
                };
                teardowns.finish_legacy_preparation(sensor.id, preparation);
            }
            attune_common::runtime_paths::validate_environment_path(&local.runtimes, &dir)?;
            if cache.is_ready(&dir) {
                cache.write_pack_ref_marker(&dir, pack_ref)?;
            }
            dir
        };
        let env_dir = env_dir.is_dir().then_some(env_dir.as_path());
        let mut command = match &target {
            Some(target) => build_recipe_sensor_command(target, &environment),
            None => build_sensor_command(&script.to_string_lossy(), is_native, &config,
                &pack, env_dir, &environment).1,
        };
        if stop.is_cancelled() {
            return Ok(());
        }
        let trigger_types: Vec<_> = executable.triggers.iter().map(|trigger| &trigger.r#ref).collect();
        command
            .current_dir(&pack)
            .env("ATTUNE_API_URL", api.api_url())
            .env("ATTUNE_API_TOKEN", &launch.token)
            .env("ATTUNE_PACK_REF", pack_ref)
            .env("ATTUNE_SENSOR_ID", sensor.id.to_string())
            .env("ATTUNE_SENSOR_REF", &sensor.r#ref)
            .env("ATTUNE_SENSOR_WORKLOAD_ID", launch.fence.workload_id.to_string())
            .env("ATTUNE_SENSOR_ASSIGNMENT_GENERATION", launch.fence.generation.to_string())
            .env("ATTUNE_SENSOR_TRIGGER_TYPES", serde_json::to_string(&trigger_types)?)
            .env("ATTUNE_ARTIFACTS_DIR", &local.artifacts);
        if let Some(notifier) = &local.notifier {
            apply_notifier_env(&mut command, notifier, false);
        }
        apply_runtime_env_vars(&mut command, &config, &pack, env_dir);
        let mut command = match &target {
            Some(target) => target.sandbox_invocation(command.into_std(), &environment)?.into(),
            None => sandbox_sensor_command(command, &environment, &pack, env_dir)?,
        };
        let bootstrap = serde_json::to_vec(&serde_json::json!({
            "config": launch.config, "triggers": launch.triggers,
        }))?;
        if bootstrap.len() > 32 * 1024 * 1024 {
            return Err(anyhow!("Sensor bootstrap exceeds its 32 MiB delivery limit"));
        }
        if stop.is_cancelled() || Instant::now() >= *lease_cutoff.borrow() - LEASE_TEARDOWN_RESERVE {
            return Ok(());
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let (child, group) = spawn_sensor_process(&mut command, *lease_cutoff.borrow() - LEASE_TEARDOWN_RESERVE)?;
        teardowns.mark_spawned(launch.fence);
        let process = generation.process.insert(UnconfirmedSensorTeardown {
            child,
            group,
            target: target.take(),
            report: SensorProcessReport::Stopped,
            output: JoinSet::new(),
            segment_writers: Default::default(),
            writers_closed: None,
            log_deadline: None,
        });
        let child = &mut process.child;
        let output = &mut process.output;
        let result = async {
            let writer = |channel| {
                crate::sensor_log::RotatingLogWriter::new_managed(
                    api.clone(), session.clone(), &launch.token, launch.fence, channel,
                )
            };
            let stdout = writer(LogChannel::Stdout);
            let stderr = writer(LogChannel::Stderr);
            process.segment_writers = [stdout.completion(), stderr.completion()];
            output.spawn(forward_log(child.stdout.take().ok_or_else(|| anyhow!("Missing sensor stdout"))?, stdout));
            output.spawn(forward_log(child.stderr.take().ok_or_else(|| anyhow!("Missing sensor stderr"))?, stderr));
            let bootstrap_result = tokio::select! {
                _ = stop.cancelled() => Ok(()),
                result = deliver_sensor_bootstrap(child, &bootstrap, Duration::from_secs(10)) => result,
            };
            bootstrap_result?;
            if stop.is_cancelled() {
                return Ok(());
            }
            let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
            if let Some(pid) = pid {
                let report = SensorProcessReport::Running { pid };
                match stop.run_until_cancelled(publish_process(api, session, launch.fence, report)).await {
                    None => return Ok(()),
                    Some(Err(error)) => {
                        warn!(%error, sensor = sensor.id, "Managed sensor startup was not acknowledged");
                    }
                    Some(Ok(())) => {}
                }
            }
            let expires = parse_sensor_token_expiry(&launch.token_expiry)?;
            let rotate = sensor_token_rotation_delay(Utc::now(), expires);
            tokio::select! {
                _ = stop.cancelled() => Ok(()),
                _ = tokio::time::sleep(rotate) => Ok(()),
                exit = process.group.reap_exited_leader(child) => Err(anyhow!("Sensor process exited ({})", exit?)),
            }
        }.await;
        process.report = terminal_process_report(&result);
        let teardown = async {
            let lease_expires = *lease_cutoff.borrow();
            let grace = managed_termination_grace(manager_stop, &teardowns.shutdown_deadline, lease_expires);
            terminate_sensor_child_with_grace(child, &process.group, &sensor.r#ref, grace)
                .await
                .context("Failed to reap managed sensor")?;
            process.group.confirm_exit().await
        }.await;
        if let Err(error) = teardown {
            teardowns.log_drain_failed.store(true, Ordering::Release);
            output.shutdown().await;
            return Err(error);
        }
        let log_deadline = (*lease_cutoff.borrow() - Duration::from_secs(1))
            .min(Instant::now() + Duration::from_secs(10));
        process.log_deadline = Some(log_deadline);
        let joined = async {
            while let Some(result) = output.join_next().await {
                teardowns.record_log_result(result);
            }
        };
        let logs_joined = tokio::select! {
            _ = wait_for_shutdown_phase(manager_stop, &teardowns.shutdown_deadline, Duration::from_secs(2)) => false,
            result = tokio::time::timeout_at(log_deadline, joined) => result.is_ok(),
        };
        if !logs_joined {
            while let Some(result) = output.try_join_next() {
                teardowns.record_log_result(result);
            }
            if !output.is_empty() {
                teardowns.log_drain_failed.store(true, Ordering::Release);
                output.shutdown().await;
            }
        }
        let writer_deadline = *lease_cutoff.borrow();
        let writers_closed = process.join_segment_writers(teardowns);
        generation.confirmed = tokio::select! {
            _ = wait_for_shutdown_phase(manager_stop, &teardowns.shutdown_deadline, Duration::from_secs(1)) => false,
            result = tokio::time::timeout_at(writer_deadline, writers_closed.cancelled()) => result.is_ok(),
        };
        if !generation.confirmed {
            teardowns.log_drain_failed.store(true, Ordering::Release);
        }
        result
    }.await;
    if let Some(target) = target {
        teardowns.schedule_runtime_cleanup(sensor.id, target);
    }
    result
}

async fn forward_log(
    mut output: impl AsyncRead + Unpin + Send + 'static,
    mut writer: crate::sensor_log::RotatingLogWriter,
) -> Result<()> {
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut failure = None;
    let mut interrupted = false;
    loop {
        match output.read(&mut buffer).await {
            Ok(0) => break,
            Ok(n) => {
                if let Err(error) = writer.write_bytes(&buffer[..n]).await {
                    failure.get_or_insert_with(|| {
                        warn!(%error, "Could not append managed sensor log output");
                        error
                    });
                }
            }
            Err(error) => {
                interrupted = true;
                failure.get_or_insert(error.into());
                break;
            }
        }
    }
    let sealed = writer.close(interrupted).await;
    failure.map_or(sealed, Err)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[tokio::test]
    async fn preparation_sweep_settles_after_legacy_cleanup_and_late_recipe_exit() {
        let pending = PendingTeardowns::default();
        let legacy = pending.track_legacy_preparation(1);
        let (finish, wait) = tokio::sync::oneshot::channel();
        let cleanup = legacy.0.tasks.spawn(async move { wait.await.unwrap() });
        drop(legacy);
        let mut recipe = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let group = recipe.id().unwrap();
        let _ = pending
            .prepare(2, CancellationToken::new(), move |_| {
                std::future::ready(Err(runtime_lifecycle::Error::UnconfirmedTeardown {
                    source: Arc::new(runtime_lifecycle::Error::Invalid(
                        "Fixture writers still live".into(),
                    )),
                    group: Some(group),
                }))
            })
            .await;
        let lease_expires = Instant::now() + Duration::from_secs(20);
        let (_, lease) = watch::channel(lease_expires);
        let reports = std::sync::Mutex::new(Vec::new());
        let report = |fence: SensorWorkloadFence, _| {
            reports.lock().unwrap().push(fence.workload_id);
            std::future::ready(Ok(()))
        };
        for sensor in [1, 2] {
            let fence = SensorWorkloadFence {
                workload_id: sensor,
                generation: 1,
                worker_id: 3,
                worker_instance: Uuid::new_v4(),
            };
            queue_sensor_settlement(
                GenerationChild {
                    teardowns: &pending,
                    sensor,
                    fence,
                    lease: &lease,
                    process: None,
                    confirmed: false,
                    owns_settlement: true,
                    release_unstarted: false,
                },
                SensorSettlement {
                    fence,
                    operation: SensorSettlementOperation::Report(SensorProcessReport::Stopped),
                    lease_expires,
                    report_attempted: false,
                },
                report,
            )
            .await;
        }
        reconcile_retained_teardowns(&pending, report, None, None).await;
        let before = reports.lock().unwrap().clone();
        finish.send(()).unwrap();
        cleanup.await.unwrap();
        recipe.kill().await.unwrap();
        reconcile_retained_teardowns(&pending, report, None, None).await;
        assert!(before.is_empty());
        let mut actual = reports.into_inner().unwrap();
        actual.sort_unstable();
        assert_eq!(actual, [1, 2]);
        assert!(!pending.has_pending_teardown().await);
    }

    #[tokio::test]
    async fn startup_settles_only_after_confirmed_preparation_cancellation() {
        for confirmed in [true, false] {
            let pending = PendingTeardowns::default();
            let fence = SensorWorkloadFence {
                workload_id: 1,
                generation: 2,
                worker_id: 3,
                worker_instance: Uuid::new_v4(),
            };
            let lease_expires = Instant::now() + Duration::from_secs(10);
            let (_, lease) = watch::channel(lease_expires);
            let failure = if confirmed {
                runtime_lifecycle::Error::PreparationCancelled
            } else {
                runtime_lifecycle::Error::UnconfirmedTeardown {
                    source: Arc::new(runtime_lifecycle::Error::Invalid(
                        "Build group still exists".into(),
                    )),
                    group: None,
                }
            };
            assert!(pending
                .prepare(1, CancellationToken::new(), |_| std::future::ready(Err(
                    failure
                )))
                .await
                .is_err());
            let reported = AtomicBool::new(false);
            queue_sensor_settlement(
                GenerationChild {
                    teardowns: &pending,
                    sensor: 1,
                    fence,
                    lease: &lease,
                    process: None,
                    confirmed: false,
                    owns_settlement: true,
                    release_unstarted: false,
                },
                SensorSettlement {
                    fence,
                    operation: SensorSettlementOperation::Report(SensorProcessReport::Stopped),
                    lease_expires,
                    report_attempted: false,
                },
                |_, _| {
                    reported.store(true, Ordering::Release);
                    std::future::ready(Ok(()))
                },
            )
            .await;
            assert_eq!(reported.load(Ordering::Acquire), confirmed);
            assert_eq!(pending.has_pending_teardown().await, !confirmed);
        }
    }

    #[tokio::test]
    async fn aborting_preparation_settles_the_generation_after_tracked_teardown() {
        let pending = Arc::new(PendingTeardowns::default());
        let fence = SensorWorkloadFence {
            workload_id: 1,
            generation: 2,
            worker_id: 3,
            worker_instance: Uuid::new_v4(),
        };
        let (started, ready) = tokio::sync::oneshot::channel();
        let (cancelled, observed) = tokio::sync::oneshot::channel();
        let (allow_exit, exit) = tokio::sync::oneshot::channel();
        let task = {
            let pending = pending.clone();
            tokio::spawn(async move {
                let (_, lease) = watch::channel(Instant::now() + Duration::from_secs(10));
                let _generation = GenerationChild {
                    teardowns: &pending,
                    sensor: 1,
                    fence,
                    lease: &lease,
                    process: None,
                    confirmed: false,
                    owns_settlement: true,
                    release_unstarted: false,
                };
                pending
                    .prepare(1, CancellationToken::new(), |stop| async move {
                        started.send(()).unwrap();
                        stop.cancelled().await;
                        cancelled.send(()).unwrap();
                        exit.await.unwrap();
                        Err(runtime_lifecycle::Error::PreparationCancelled)
                    })
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(2), ready)
            .await
            .unwrap()
            .unwrap();
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        tokio::time::timeout(Duration::from_secs(2), observed)
            .await
            .unwrap()
            .unwrap();
        assert!(pending.teardown_blocks_launch(1).await);
        let reports = std::sync::Mutex::new(Vec::new());
        let settle = |fence, report| {
            reports.lock().unwrap().push((fence, report));
            std::future::ready(Ok(()))
        };
        reconcile_retained_teardowns(&pending, settle, None, None).await;
        let before = reports.lock().unwrap().len();
        allow_exit.send(()).unwrap();
        settle_teardowns_before_shutdown(&pending, settle, Instant::now() + Duration::from_secs(2))
            .await;
        assert_eq!(before, 0);
        assert!(matches!(
            reports.into_inner().unwrap().as_slice(),
            [(actual, SensorSettlementOperation::Report(SensorProcessReport::Stopped))] if *actual == fence
        ));
        assert!(!pending.has_pending_teardown().await);
    }

    #[tokio::test]
    async fn aborted_generation_keeps_session_ineligible_for_withdrawal() {
        let pending = Arc::new(PendingTeardowns::default());
        let fence = SensorWorkloadFence {
            workload_id: 1,
            generation: 2,
            worker_id: 3,
            worker_instance: Uuid::new_v4(),
        };
        let (spawned, ready) = tokio::sync::oneshot::channel();
        let generation = tokio::spawn({
            let pending = pending.clone();
            async move {
                pending.mark_spawned(fence);
                spawned.send(()).unwrap();
                std::future::pending::<()>().await;
            }
        });
        ready.await.unwrap();
        generation.abort();
        assert!(generation.await.unwrap_err().is_cancelled());
        assert!(pending.sensors.lock().await.is_empty());
        assert!(pending.has_pending_teardown().await);
        pending.transfer_spawned_teardown(fence);
        assert!(!pending.has_pending_teardown().await);
    }

    #[tokio::test]
    async fn retained_log_cutoff_joins_blocked_output_before_settlement() {
        check_retained_log_cutoff(false).await;
    }

    #[tokio::test]
    async fn retained_log_cutoff_preserves_successful_output_results() {
        check_retained_log_cutoff(true).await;
    }

    async fn check_retained_log_cutoff(output_completed: bool) {
        let pending = PendingTeardowns::default();
        let fence = SensorWorkloadFence {
            workload_id: 1,
            generation: 1,
            worker_id: 3,
            worker_instance: Uuid::new_v4(),
        };
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let group = SensorProcessGroup::new(child.id());
        child.kill().await.unwrap();
        let finished = CancellationToken::new();
        let (ready, started) = tokio::sync::oneshot::channel();
        let mut output = JoinSet::new();
        let writer = output.spawn({
            let finished = finished.clone();
            async move {
                let _finished = finished.drop_guard();
                ready.send(()).unwrap();
                if output_completed {
                    Ok(())
                } else {
                    std::future::pending().await
                }
            }
        });
        timeout(Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap();
        if output_completed {
            timeout(Duration::from_secs(2), async {
                while !writer.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        pending.sensors.lock().await.insert(
            1,
            DeferredSensorTeardown {
                process: Some(UnconfirmedSensorTeardown {
                    child,
                    group,
                    target: None,
                    report: SensorProcessReport::Stopped,
                    output,
                    segment_writers: Default::default(),
                    writers_closed: None,
                    log_deadline: None,
                }),
                settlement: SensorSettlement {
                    fence,
                    operation: SensorSettlementOperation::Report(SensorProcessReport::Stopped),
                    lease_expires: Instant::now() + Duration::from_secs(10),
                    report_attempted: false,
                },
                initial_report: std::sync::Weak::new(),
            },
        );
        let reported = AtomicBool::new(false);
        settle_teardowns_before_shutdown(
            &pending,
            |actual, _| {
                assert_eq!(actual, fence);
                assert!(finished.is_cancelled());
                reported.store(true, Ordering::Release);
                std::future::ready(Ok(()))
            },
            Instant::now() + Duration::from_secs(2),
        )
        .await;
        assert!(reported.load(Ordering::Acquire));
        assert_eq!(
            pending.log_drain_failed.load(Ordering::Acquire),
            !output_completed
        );
        assert!(!pending.has_pending_teardown().await);
    }
    #[tokio::test]
    async fn final_sweep_reaps_and_joins_writers_before_reporting_a_cancelled_generation() {
        let pending = Arc::new(PendingTeardowns::default());
        let fence = SensorWorkloadFence {
            workload_id: 1,
            generation: 1,
            worker_id: 3,
            worker_instance: Uuid::new_v4(),
        };
        let (ready, started) = tokio::sync::oneshot::channel();
        let (finish_writer, writer_finishing) = tokio::sync::oneshot::channel();
        let task = {
            let pending = pending.clone();
            tokio::spawn(async move {
                let lease = watch::channel(Instant::now() + Duration::from_secs(10)).1;
                let child = tokio::process::Command::new("/bin/sleep")
                    .arg("60")
                    .process_group(0)
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                let group = SensorProcessGroup::new(child.id());
                pending.mark_spawned(fence);
                let mut output = JoinSet::new();
                output.spawn(async move {
                    writer_finishing.await?;
                    Ok(())
                });
                let _generation = GenerationChild {
                    teardowns: &pending,
                    sensor: 1,
                    fence,
                    lease: &lease,
                    confirmed: false,
                    owns_settlement: true,
                    release_unstarted: false,
                    process: Some(UnconfirmedSensorTeardown {
                        child,
                        group,
                        target: None,
                        report: SensorProcessReport::Failed { exit_code: Some(4) },
                        output,
                        segment_writers: Default::default(),
                        writers_closed: None,
                        log_deadline: None,
                    }),
                };
                ready.send(()).unwrap();
                std::future::pending::<()>().await;
            })
        };
        started.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(pending.has_pending_teardown().await);

        let reported = AtomicBool::new(false);
        let settle = |actual, report| {
            assert_eq!(actual, fence);
            assert!(matches!(
                report,
                SensorSettlementOperation::Report(SensorProcessReport::Failed {
                    exit_code: Some(4)
                })
            ));
            reported.store(true, Ordering::Release);
            std::future::ready(Ok(()))
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                reconcile_retained_teardowns(&pending, settle, None, None).await;
                if let Some(process) = pending
                    .sensors
                    .lock()
                    .await
                    .get_mut(&1)
                    .and_then(|teardown| teardown.process.as_mut())
                {
                    if process.observe_exit().await {
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!reported.load(Ordering::Acquire));
        assert!(pending.has_pending_teardown().await);

        finish_writer.send(()).unwrap();
        settle_teardowns_before_shutdown(&pending, settle, Instant::now() + Duration::from_secs(3))
            .await;
        assert!(reported.load(Ordering::Acquire));
        assert!(!pending.has_pending_teardown().await);
    }

    #[tokio::test(start_paused = true)]
    async fn manager_shutdown_bounds_an_unresponsive_generation() {
        let stop = CancellationToken::new();
        let requested = Instant::now();
        stop.cancel();
        let (result, deadline) =
            reconcile_until_shutdown(&stop, &OnceLock::new(), std::future::pending()).await;
        assert!(result.is_err());
        assert_eq!(deadline, requested + Duration::from_secs(5));
        assert_eq!(Instant::now(), deadline);
    }

    #[tokio::test]
    async fn managed_shutdown_reaps_a_term_resistant_child_before_the_report_budget() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; printf 'ready\\n'; exec /bin/sleep 60"])
            .process_group(0)
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut ready = String::new();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        tokio::time::timeout(Duration::from_secs(3), stdout.read_line(&mut ready))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready, "ready\n");
        let stop = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let shared = OnceLock::from(deadline);
        stop.cancel();
        let group = SensorProcessGroup::new(child.id());
        tokio::time::timeout_at(
            deadline - Duration::from_secs(1),
            terminate_sensor_child_with_grace(
                &mut child,
                &group,
                "term-resistant fixture",
                managed_termination_grace(&stop, &shared, deadline + Duration::from_secs(30)),
            ),
        )
        .await
        .expect("force teardown should leave time for the terminal report")
        .unwrap();
        assert!(child.id().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn lease_loss_shortens_term_grace_while_manager_is_running() {
        let manager_stopping = CancellationToken::new();
        let lease_expires = Instant::now() + LEASE_TEARDOWN_RESERVE;
        managed_termination_grace(&manager_stopping, &OnceLock::new(), lease_expires).await;
        assert_eq!(Instant::now(), lease_expires - LEASE_REAP_RESERVE);
        assert!(!manager_stopping.is_cancelled());
    }

    #[tokio::test]
    async fn replacement_waits_for_the_previous_process_group() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let leader = child.id().unwrap();
        let mut group_member = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(i32::try_from(leader).unwrap())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        child.kill().await.unwrap();
        let fence = SensorWorkloadFence {
            workload_id: 10,
            generation: 2,
            worker_id: 3,
            worker_instance: Uuid::new_v4(),
        };
        let pending = PendingTeardowns::default();
        pending.sensors.lock().await.insert(
            1,
            DeferredSensorTeardown {
                initial_report: std::sync::Weak::new(),
                process: Some(UnconfirmedSensorTeardown {
                    child,
                    group: SensorProcessGroup::new(Some(leader)),
                    target: None,
                    report: SensorProcessReport::Failed { exit_code: Some(1) },
                    output: JoinSet::new(),
                    segment_writers: Default::default(),
                    writers_closed: None,
                    log_deadline: None,
                }),
                settlement: SensorSettlement {
                    fence,
                    operation: SensorSettlementOperation::Report(SensorProcessReport::Failed {
                        exit_code: Some(1),
                    }),
                    lease_expires: Instant::now() + Duration::from_secs(30),
                    report_attempted: false,
                },
            },
        );
        let blocked = confirmed_sensor_settlement(&pending, 1, None)
            .await
            .is_err();
        let unrelated = confirmed_sensor_settlement(&pending, 2, None)
            .await
            .unwrap();
        let attempts = std::sync::Mutex::new(Vec::new());
        let settle = |fence, report| {
            let mut attempts = attempts.lock().unwrap();
            attempts.push((fence, report));
            std::future::ready(if attempts.len() <= 2 {
                Err(Error::RetryableTransport(
                    "fixture transient failure".into(),
                ))
            } else {
                Ok(())
            })
        };
        reconcile_retained_teardowns(&pending, settle, None, None).await;
        let retry_pending = pending.sensors.lock().await.contains_key(&1);
        group_member.kill().await.unwrap();
        settle_teardowns_before_shutdown(&pending, settle, Instant::now() + Duration::from_secs(1))
            .await;
        assert!(blocked);
        assert!(unrelated.is_none());
        assert!(retry_pending);
        let attempts = attempts.into_inner().unwrap();
        assert_eq!(attempts.len(), 3);
        for (reported_fence, report) in attempts {
            assert_eq!(reported_fence, fence);
            assert!(matches!(
                report,
                SensorSettlementOperation::Report(SensorProcessReport::Failed {
                    exit_code: Some(1)
                })
            ));
        }
        assert!(pending.sensors.lock().await.is_empty());
    }

    #[tokio::test]
    async fn expired_deferred_report_is_recorded_as_unacknowledged() {
        let pending = PendingTeardowns::default();
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let leader = child.id().unwrap();
        child.kill().await.unwrap();
        pending.sensors.lock().await.insert(
            1,
            DeferredSensorTeardown {
                initial_report: std::sync::Weak::new(),
                process: Some(UnconfirmedSensorTeardown {
                    child,
                    group: SensorProcessGroup::new(Some(leader)),
                    target: None,
                    report: SensorProcessReport::Stopped,
                    output: JoinSet::new(),
                    segment_writers: Default::default(),
                    writers_closed: None,
                    log_deadline: None,
                }),
                settlement: SensorSettlement {
                    fence: SensorWorkloadFence {
                        workload_id: 1,
                        generation: 1,
                        worker_id: 3,
                        worker_instance: Uuid::new_v4(),
                    },
                    operation: SensorSettlementOperation::Report(SensorProcessReport::Stopped),
                    lease_expires: Instant::now(),
                    report_attempted: false,
                },
            },
        );
        let attempted = AtomicBool::new(false);
        settle_teardowns_before_shutdown(
            &pending,
            |_, _| {
                attempted.store(true, Ordering::Release);
                std::future::ready(Ok(()))
            },
            Instant::now() + Duration::from_secs(1),
        )
        .await;

        assert!(!attempted.load(Ordering::Acquire));
        assert!(pending.sensors.lock().await.is_empty());
        assert!(pending.settlement_failed.load(Ordering::Acquire));
    }

    #[tokio::test(start_paused = true)]
    async fn live_terminal_report_precedes_expired_receipt_checks() {
        let pending = PendingTeardowns::default();
        let now = Instant::now();
        let live = 5;
        for id in 1..=live {
            pending.sensors.lock().await.insert(
                id,
                DeferredSensorTeardown {
                    initial_report: std::sync::Weak::new(),
                    process: None,
                    settlement: SensorSettlement {
                        fence: SensorWorkloadFence {
                            workload_id: id,
                            generation: 1,
                            worker_id: 3,
                            worker_instance: Uuid::new_v4(),
                        },
                        operation: SensorSettlementOperation::Report(SensorProcessReport::Stopped),
                        lease_expires: if id == live {
                            now + Duration::from_millis(500)
                        } else {
                            now
                        },
                        report_attempted: id != live,
                    },
                },
            );
        }
        let reported = AtomicBool::new(false);
        reconcile_retained_teardowns(
            &pending,
            |fence, _| {
                let reported = &reported;
                async move {
                    if fence.workload_id == live {
                        reported.store(true, Ordering::Release);
                        Ok(())
                    } else {
                        std::future::pending().await
                    }
                }
            },
            None,
            None,
        )
        .await;
        assert!(reported.load(Ordering::Acquire));
        assert!(!pending.sensors.lock().await.contains_key(&live));
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_receipt_can_be_acknowledged_after_the_local_lease_cutoff() {
        let pending = PendingTeardowns::default();
        let fence = SensorWorkloadFence {
            workload_id: 1,
            generation: 1,
            worker_id: 3,
            worker_instance: Uuid::new_v4(),
        };
        let lease_expires = Instant::now() + Duration::from_secs(1);
        pending.sensors.lock().await.insert(
            1,
            DeferredSensorTeardown {
                initial_report: std::sync::Weak::new(),
                process: None,
                settlement: SensorSettlement {
                    fence,
                    operation: SensorSettlementOperation::Report(SensorProcessReport::Stopped),
                    lease_expires,
                    report_attempted: false,
                },
            },
        );
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let settle = |reported, outcome| {
            let attempts = &attempts;
            async move {
                assert_eq!(reported, fence);
                assert!(matches!(
                    outcome,
                    SensorSettlementOperation::Report(SensorProcessReport::Stopped)
                ));
                if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                    assert!(Instant::now() < lease_expires);
                    std::future::pending::<()>().await;
                }
                assert!(Instant::now() >= lease_expires);
                Ok(())
            }
        };
        assert!(tokio::time::timeout(
            Duration::from_millis(500),
            reconcile_retained_teardowns(&pending, settle, None, None),
        )
        .await
        .is_err());
        assert!(pending.sensors.lock().await[&1].settlement.report_attempted);
        tokio::time::sleep_until(lease_expires).await;
        settle_teardowns_before_shutdown(&pending, settle, lease_expires + Duration::from_secs(2))
            .await;
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        assert!(pending.sensors.lock().await.is_empty());
        assert!(!pending.settlement_failed.load(Ordering::Acquire));
    }

    #[tokio::test(start_paused = true)]
    async fn newly_confirmed_generation_reports_while_a_previous_sweep_is_blocked() {
        let pending = PendingTeardowns::default();
        let settlement = |sensor, lease_expires| SensorSettlement {
            fence: SensorWorkloadFence {
                workload_id: sensor,
                generation: 1,
                worker_id: 3,
                worker_instance: Uuid::new_v4(),
            },
            operation: SensorSettlementOperation::Report(SensorProcessReport::Stopped),
            lease_expires,
            report_attempted: false,
        };
        pending.sensors.lock().await.insert(
            1,
            DeferredSensorTeardown {
                process: None,
                settlement: settlement(1, Instant::now() + Duration::from_secs(30)),
                initial_report: std::sync::Weak::new(),
            },
        );
        let started = Notify::new();
        let stop = CancellationToken::new();
        let send = |_, _| {
            let started = &started;
            async move {
                started.notify_one();
                std::future::pending().await
            }
        };
        let ((), ()) = tokio::join!(
            reconcile_retained_teardowns(&pending, send, None, Some(&stop)),
            async {
                if tokio::time::timeout(Duration::from_secs(1), started.notified())
                    .await
                    .is_err()
                {
                    stop.cancel();
                    panic!("Deferred settlement sweep did not start the first terminal report");
                }
                let cutoff = Instant::now() + Duration::from_millis(500);
                let reported = AtomicBool::new(false);
                let lease = watch::channel(cutoff).1;
                let completed = settlement(2, cutoff);
                let generation = GenerationChild {
                    teardowns: &pending,
                    sensor: 2,
                    fence: completed.fence,
                    lease: &lease,
                    process: None,
                    confirmed: true,
                    owns_settlement: true,
                    release_unstarted: false,
                };
                queue_sensor_settlement(generation, completed, |fence, _| {
                    assert_eq!(fence.workload_id, 2);
                    assert!(Instant::now() < cutoff);
                    reported.store(true, Ordering::Release);
                    std::future::ready(Ok(()))
                })
                .await;
                stop.cancel();
                assert!(reported.load(Ordering::Acquire));
                assert!(!pending.sensors.lock().await.contains_key(&2));
            },
        );
    }

    #[tokio::test]
    async fn retained_child_exit_is_observed_while_a_report_is_waiting() {
        observe_retained_child_exit(1, false).await;
    }

    #[tokio::test]
    async fn retained_child_exit_is_observed_with_no_reports_in_flight() {
        observe_retained_child_exit(0, false).await;
    }

    #[tokio::test]
    async fn retained_child_reports_while_expired_receipt_checks_are_waiting() {
        observe_retained_child_exit(3, true).await;
    }

    async fn observe_retained_child_exit(blocked_reports: usize, expired: bool) {
        let pending = PendingTeardowns::default();
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "read -r line || exit 0"])
            .stdin(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let group = SensorProcessGroup::new(child.id());
        let blocked = SensorWorkloadFence {
            workload_id: 1,
            generation: 1,
            worker_id: 3,
            worker_instance: Uuid::new_v4(),
        };
        let exiting = SensorWorkloadFence {
            workload_id: 2,
            ..blocked
        };
        let operation = SensorSettlementOperation::Report(SensorProcessReport::Stopped);
        let lease_expires = Instant::now()
            + if expired {
                Duration::from_millis(750)
            } else {
                Duration::from_secs(2)
            };
        pending.sensors.lock().await.extend([
            (
                1,
                DeferredSensorTeardown {
                    process: None,
                    settlement: SensorSettlement {
                        fence: blocked,
                        operation,
                        lease_expires: Instant::now() + Duration::from_secs(10),
                        report_attempted: false,
                    },
                    initial_report: std::sync::Weak::new(),
                },
            ),
            (
                2,
                DeferredSensorTeardown {
                    process: Some(UnconfirmedSensorTeardown {
                        child,
                        group,
                        target: None,
                        report: SensorProcessReport::Stopped,
                        output: JoinSet::new(),
                        segment_writers: Default::default(),
                        writers_closed: None,
                        log_deadline: None,
                    }),
                    settlement: SensorSettlement {
                        fence: exiting,
                        operation,
                        lease_expires,
                        report_attempted: false,
                    },
                    initial_report: std::sync::Weak::new(),
                },
            ),
        ]);
        if expired {
            let mut sensors = pending.sensors.lock().await;
            sensors.remove(&1);
            for sensor in 3..7 {
                sensors.insert(
                    sensor,
                    DeferredSensorTeardown {
                        process: None,
                        settlement: SensorSettlement {
                            fence: SensorWorkloadFence {
                                workload_id: sensor,
                                ..blocked
                            },
                            operation,
                            lease_expires: Instant::now(),
                            report_attempted: true,
                        },
                        initial_report: std::sync::Weak::new(),
                    },
                );
            }
        } else if blocked_reports == 0 {
            pending.sensors.lock().await.remove(&1);
        }
        let started = tokio::sync::Semaphore::new(0);
        let reported = Notify::new();
        let stop = CancellationToken::new();
        let settle = |fence, _| {
            let started = &started;
            let reported = &reported;
            async move {
                if fence != exiting {
                    started.add_permits(1);
                    return std::future::pending().await;
                }
                reported.notify_one();
                Ok(())
            }
        };
        let ((), (started, reported)) = tokio::join!(
            reconcile_retained_teardowns(&pending, settle, None, Some(&stop)),
            async {
                let started = timeout(
                    Duration::from_secs(1),
                    started.acquire_many(blocked_reports as u32),
                )
                .await;
                // EOF lets the child exit without a segment-writer notification.
                drop(input);
                let reported = tokio::time::timeout_at(lease_expires, reported.notified()).await;
                stop.cancel();
                (started, reported)
            },
        );
        if let Some(mut process) = pending
            .sensors
            .lock()
            .await
            .remove(&2)
            .and_then(|teardown| teardown.process)
        {
            timeout(Duration::from_secs(2), process.child.wait())
                .await
                .unwrap()
                .unwrap();
        }
        started
            .expect("the blocked reports must enter their RPCs")
            .unwrap()
            .forget();
        reported.expect("the later exit must be reported before its lease cutoff");
    }

    #[tokio::test]
    async fn retained_segment_writer_wakes_and_retries_settlement_while_another_report_waits() {
        use attune_common::artifact_transport::VolumeTransport;
        use attune_common::log_stream::{SegmentedLogConfig, SegmentedLogWriter};

        let pending = PendingTeardowns::default();
        let root = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let group = SensorProcessGroup::new(child.id());
        child.kill().await.unwrap();
        let writer = SegmentedLogWriter::new(
            Arc::new(VolumeTransport::new(root.path().to_str().unwrap())),
            1,
            SegmentedLogConfig {
                initial_segment_bytes: 8,
                max_segment_bytes: 8,
                flush_interval_ms: 100,
                retry_max_attempts: 1,
                retry_attempt_timeout_ms: 100,
                retry_initial_backoff_ms: 10,
                retry_max_backoff_ms: 10,
                finalization_timeout_ms: 100,
            },
        )
        .unwrap();
        let completion = SegmentWriterCompletion::default();
        completion.retain_task(writer.task_handle());
        let fence = SensorWorkloadFence {
            workload_id: 1,
            generation: 1,
            worker_id: 3,
            worker_instance: Uuid::new_v4(),
        };
        let blocked = SensorWorkloadFence {
            workload_id: 2,
            ..fence
        };
        let operation = SensorSettlementOperation::Report(SensorProcessReport::Stopped);
        pending.sensors.lock().await.insert(
            2,
            DeferredSensorTeardown {
                process: None,
                settlement: SensorSettlement {
                    fence: blocked,
                    operation,
                    lease_expires: Instant::now() + Duration::from_secs(10),
                    report_attempted: false,
                },
                initial_report: std::sync::Weak::new(),
            },
        );
        let started = Notify::new();
        let reported = Notify::new();
        let stop = CancellationToken::new();
        let first_attempt = std::sync::Mutex::new(None::<Instant>);
        let settle = |actual, _| {
            let started = &started;
            let reported = &reported;
            let first_attempt = &first_attempt;
            async move {
                if actual == blocked {
                    started.notify_one();
                    return std::future::pending().await;
                }
                assert_eq!(actual, fence);
                let mut first = first_attempt.lock().unwrap();
                if let Some(started) = *first {
                    assert!(started.elapsed() >= SETTLEMENT_RETRY_DELAY);
                } else {
                    *first = Some(Instant::now());
                    return Err(Error::RetryableTransport(
                        "fixture transient failure".into(),
                    ));
                }
                reported.notify_one();
                Ok(())
            }
        };
        let ((), report) = tokio::join!(
            reconcile_retained_teardowns(&pending, settle, None, Some(&stop)),
            async {
                timeout(Duration::from_secs(1), started.notified())
                    .await
                    .unwrap();
                pending.sensors.lock().await.insert(
                    1,
                    DeferredSensorTeardown {
                        process: Some(UnconfirmedSensorTeardown {
                            child,
                            group,
                            target: None,
                            report: SensorProcessReport::Stopped,
                            output: JoinSet::new(),
                            segment_writers: [completion, SegmentWriterCompletion::default()],
                            writers_closed: None,
                            log_deadline: None,
                        }),
                        settlement: SensorSettlement {
                            fence,
                            operation,
                            lease_expires: Instant::now() + Duration::from_secs(2),
                            report_attempted: false,
                        },
                        initial_report: std::sync::Weak::new(),
                    },
                );
                pending.settlement_ready.notify_one();
                let report = timeout(Duration::from_secs(2), reported.notified()).await;
                stop.cancel();
                report
            },
        );
        report.expect("ready retained report should retry before the other report returns");
        pending.runtime_cleanup.tasks.close();
        timeout(Duration::from_secs(2), pending.runtime_cleanup.tasks.wait())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn confirmed_legacy_preparation_does_not_keep_the_sensor_retained() {
        let pending = PendingTeardowns::default();
        let preparation = pending.track_legacy_preparation(1);
        pending.finish_legacy_preparation(1, preparation);
        assert!(!pending.has_pending_teardown().await);
    }

    #[tokio::test]
    async fn cancelled_recipe_hands_removal_to_runtime_cleanup() {
        let pending = PendingTeardowns::default();
        let root = tempfile::tempdir().unwrap();
        let generation = root.path().join("generation");
        tokio::fs::create_dir(&generation).await.unwrap();
        let cancelled =
            pending
                .prepare(1, CancellationToken::new(), {
                    let generation = generation.clone();
                    move |_| async move {
                        Err(runtime_lifecycle::Error::CancelledGeneration { generation })
                    }
                })
                .await;
        assert!(matches!(
            cancelled,
            Err(runtime_lifecycle::Error::PreparationCancelled)
        ));
        assert!(!pending.has_pending_teardown().await);
        pending.runtime_cleanup.tasks.close();
        timeout(Duration::from_secs(2), pending.runtime_cleanup.tasks.wait())
            .await
            .unwrap();
        assert!(!generation.exists());
        assert!(!pending.runtime_cleanup.failed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn shutdown_retries_cancellation_of_an_unacknowledged_admission() {
        let pending = PendingTeardowns::default();
        let request = Uuid::new_v4();
        pending.admissions.lock().unwrap().insert(1, request);
        let deadline = Instant::now() + Duration::from_secs(2);
        let attempted = AtomicBool::new(false);
        cancel_pending_admissions(
            &pending,
            |actual| {
                assert_eq!(actual, request);
                let result = if attempted.swap(true, Ordering::AcqRel) {
                    Ok(())
                } else {
                    Err(Error::RetryableTransport("lost acknowledgement".into()))
                };
                std::future::ready(result)
            },
            deadline,
        )
        .await;
        assert!(!pending.has_pending_teardown().await);
    }

    #[tokio::test]
    async fn cancelled_unstarted_generation_retains_its_exact_settlement() {
        let pending = PendingTeardowns::default();
        let fence = SensorWorkloadFence {
            workload_id: 1,
            generation: 2,
            worker_id: 3,
            worker_instance: Uuid::new_v4(),
        };
        let lease = watch::channel(Instant::now() + Duration::from_secs(10)).1;
        drop(GenerationChild {
            teardowns: &pending,
            sensor: 1,
            fence,
            lease: &lease,
            process: None,
            confirmed: false,
            owns_settlement: true,
            release_unstarted: false,
        });
        assert!(pending.has_pending_teardown().await);
        let reported = AtomicBool::new(false);
        reconcile_retained_teardowns(
            &pending,
            |actual, report| {
                assert_eq!(actual, fence);
                assert!(matches!(
                    report,
                    SensorSettlementOperation::Report(SensorProcessReport::Stopped)
                ));
                reported.store(true, Ordering::Release);
                std::future::ready(Ok(()))
            },
            None,
            None,
        )
        .await;
        assert!(reported.load(Ordering::Acquire));
        assert!(!pending.has_pending_teardown().await);
    }

    #[tokio::test]
    async fn lost_unstarted_release_acknowledgement_retries_release() {
        let pending = PendingTeardowns::default();
        let fence = SensorWorkloadFence {
            workload_id: 1,
            generation: 2,
            worker_id: 3,
            worker_instance: Uuid::new_v4(),
        };
        let lease_expires = Instant::now();
        let lease = watch::channel(lease_expires).1;
        let generation = GenerationChild {
            teardowns: &pending,
            sensor: 1,
            fence,
            lease: &lease,
            process: None,
            confirmed: false,
            owns_settlement: true,
            release_unstarted: true,
        };
        queue_sensor_settlement(
            generation,
            SensorSettlement {
                fence,
                operation: SensorSettlementOperation::Release,
                lease_expires,
                report_attempted: false,
            },
            |actual, operation| {
                assert_eq!(actual, fence);
                assert!(matches!(operation, SensorSettlementOperation::Release));
                std::future::ready(Err(Error::RetryableTransport("lost response".into())))
            },
        )
        .await;
        assert!(pending.has_pending_teardown().await);
        reconcile_retained_teardowns(
            &pending,
            |actual, operation| {
                assert_eq!(actual, fence);
                assert!(matches!(operation, SensorSettlementOperation::Release));
                std::future::ready(Ok(()))
            },
            None,
            None,
        )
        .await;
        assert!(!pending.has_pending_teardown().await);
        assert!(!pending.settlement_failed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn deferred_settlements_do_not_wait_for_another_report() {
        let pending = PendingTeardowns::default();
        for sensor in [1, 2] {
            let mut child = tokio::process::Command::new("sleep")
                .arg("60")
                .process_group(0)
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let leader = child.id().unwrap();
            child.kill().await.unwrap();
            pending.sensors.lock().await.insert(
                sensor,
                DeferredSensorTeardown {
                    initial_report: std::sync::Weak::new(),
                    process: Some(UnconfirmedSensorTeardown {
                        child,
                        group: SensorProcessGroup::new(Some(leader)),
                        target: None,
                        report: SensorProcessReport::Stopped,
                        output: JoinSet::new(),
                        segment_writers: Default::default(),
                        writers_closed: None,
                        log_deadline: None,
                    }),
                    settlement: SensorSettlement {
                        fence: SensorWorkloadFence {
                            workload_id: sensor,
                            generation: 1,
                            worker_id: 3,
                            worker_instance: Uuid::new_v4(),
                        },
                        operation: SensorSettlementOperation::Report(SensorProcessReport::Stopped),
                        lease_expires: Instant::now() + Duration::from_secs(20 + sensor as u64),
                        report_attempted: false,
                    },
                },
            );
        }
        let second = tokio::sync::Notify::new();
        let stop = CancellationToken::new();
        let settle = |fence: SensorWorkloadFence, _| {
            let second = &second;
            async move {
                if fence.workload_id == 1 {
                    std::future::pending::<()>().await;
                } else {
                    second.notify_one();
                }
                Ok(())
            }
        };
        let ((), independent) = tokio::join!(
            reconcile_retained_teardowns(&pending, settle, None, Some(&stop)),
            async {
                let result = tokio::time::timeout(Duration::from_secs(2), second.notified()).await;
                stop.cancel();
                result
            }
        );
        independent.expect("second sensor must settle while the first report is still waiting");
        assert_eq!(
            pending
                .sensors
                .lock()
                .await
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![1]
        );
        settle_teardowns_before_shutdown(
            &pending,
            |fence, report| async move {
                assert_eq!(fence.workload_id, 1);
                assert!(matches!(
                    report,
                    SensorSettlementOperation::Report(SensorProcessReport::Stopped)
                ));
                Ok(())
            },
            Instant::now() + Duration::from_secs(1),
        )
        .await;
        assert!(pending.sensors.lock().await.is_empty());
    }
}
