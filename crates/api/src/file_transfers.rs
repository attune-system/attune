//! Instance-owned resource admission and joined file-publication tasks.
//! Cancellation stops a local task, never certifies provider settlement.
use attune_common::blob_store::{
    BlobStore, BlobStoreError, ObjectKey, ProviderVersion, RejectedStagedObject,
    StagedObjectVerification, StoredObject,
};
use std::{
    collections::HashMap,
    future::Future,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    sync::{watch, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
};
use tokio_util::{
    sync::CancellationToken,
    task::{task_tracker::TaskTrackerToken, TaskTracker},
};

const UNIT: u64 = 1024 * 1024;
// Leave time for the publication transaction before the client's 300s cutoff.
const STAGED_VERIFICATION_WAIT: Duration = Duration::from_secs(240);
const STAGED_VERIFICATION_REUSE: Duration = Duration::from_secs(300);
const MAX_STAGED_VERIFICATIONS: usize = 32;

#[derive(Debug, Clone)]
pub(crate) enum StagedVerificationError {
    Storage(BlobStoreError),
    Rejected(Box<RejectedStagedObject>),
    Unavailable,
}

#[derive(Clone)]
struct VerificationKey {
    store: Arc<dyn BlobStore>,
    object: ObjectKey,
    version: ProviderVersion,
}

impl PartialEq for VerificationKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.store, &other.store)
            && self.object == other.object
            && self.version == other.version
    }
}

impl Eq for VerificationKey {}

impl Hash for VerificationKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.store).cast::<()>().hash(state);
        self.object.hash(state);
        self.version.hash(state);
    }
}

type VerificationResult = Result<Option<Arc<StagedObjectVerification>>, StagedVerificationError>;
type VerificationReceiver = watch::Receiver<Option<VerificationResult>>;
type StagedVerifications = Mutex<HashMap<VerificationKey, Arc<VerificationReceiver>>>;
#[derive(Clone)]
pub struct FileTransfers {
    closed: Arc<Mutex<bool>>,
    memory: Arc<Semaphore>,
    slots: Arc<Semaphore>,
    budget: u64,
    tasks: TaskTracker,
    cancel: CancellationToken,
    staged_verifications: Arc<StagedVerifications>,
}
pub(crate) struct FileMemoryLease {
    _memory: OwnedSemaphorePermit,
    _slot: OwnedSemaphorePermit,
}
pub(crate) struct FileUploadLease {
    _memory: FileMemoryLease,
    _task: TaskTrackerToken,
}
impl FileTransfers {
    pub fn new(budget: u64, concurrency: usize) -> Self {
        assert!(
            budget >= UNIT
                && budget.is_multiple_of(UNIT)
                && budget / UNIT <= u32::MAX as u64
                && (1..=1024).contains(&concurrency),
            "invalid file transfer resource configuration"
        );
        Self {
            closed: Arc::new(Mutex::new(false)),
            memory: Arc::new(Semaphore::new((budget / UNIT) as usize)),
            slots: Arc::new(Semaphore::new(concurrency)),
            budget,
            tasks: TaskTracker::new(),
            cancel: CancellationToken::new(),
            staged_verifications: Arc::default(),
        }
    }
    fn memory_lease(&self, plaintext: Option<u64>) -> Result<FileMemoryLease, String> {
        let bytes = match plaintext {
            Some(size) => attune_common::runtime_file_body::allocation_budget(size),
            None => Some(16 * UNIT),
        }
        .ok_or_else(|| {
            "File codec allocation accounting overflow; no buffer was allocated".to_string()
        })?;
        self.memory_lease_bytes(bytes)
    }
    fn memory_lease_bytes(&self, bytes: u64) -> Result<FileMemoryLease, String> {
        if bytes > self.budget {
            return Err(format!("Protected file needs {bytes} bytes of codec admission, above artifacts.protected_file_memory_budget_bytes={}; provision a larger API memory budget before retrying; the file size/authority was not changed",self.budget));
        }
        let units = u32::try_from(bytes.div_ceil(UNIT))
            .map_err(|_| "File resource accounting overflow".to_string())?;
        let slot = self.slots.clone().try_acquire_owned().map_err(|_| {
            "File transfer concurrency is exhausted or shutting down; retry later".to_string()
        })?;
        let memory = self
            .memory
            .clone()
            .try_acquire_many_owned(units)
            .map_err(|_| "Protected file memory budget is in use; retry later".to_string())?;
        Ok(FileMemoryLease {
            _memory: memory,
            _slot: slot,
        })
    }
    pub(crate) fn upload(&self, plaintext: Option<u64>) -> Result<FileUploadLease, String> {
        let closed = self.closed.lock().expect("file admission lock poisoned");
        if *closed {
            return Err("File publication is shutting down".into());
        }
        let memory = self.memory_lease(plaintext)?;
        // Count preparation as well as native I/O, before shutdown can observe
        // a closed/empty tracker and before any codec buffer is allocated.
        Ok(FileUploadLease {
            _memory: memory,
            _task: self.tasks.token(),
        })
    }
    /// One maintenance step fetches at most 16 persisted 1 MiB metadata items
    /// and one bounded management response at a time. No body bytes are loaded.
    /// Account for JSON decoding/copies as well as transport buffers.
    pub(crate) fn maintenance(&self) -> Result<FileUploadLease, String> {
        let closed = self.closed.lock().expect("file admission lock poisoned");
        if *closed {
            return Err("File maintenance is shutting down".into());
        }
        Ok(FileUploadLease {
            _memory: self.memory_lease_bytes(128 * UNIT)?,
            _task: self.tasks.token(),
        })
    }
    pub(crate) fn reader(&self, plaintext: u64) -> Result<FileMemoryLease, String> {
        let closed = self.closed.lock().expect("file admission lock poisoned");
        if *closed {
            return Err("File delivery is shutting down".into());
        }
        self.memory_lease(Some(plaintext))
    }
    pub(crate) fn spawn<F, T>(&self, lease: FileUploadLease, work: F) -> JoinHandle<Option<T>>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let cancel = self.cancel.clone();
        self.tasks.spawn(async move {
            let _lease = lease;
            tokio::select! {value=work=>Some(value),_=cancel.cancelled()=>None}
        })
    }

    pub(crate) async fn verify_staged_object(
        &self,
        store: Arc<dyn BlobStore>,
        expected: &StoredObject,
    ) -> VerificationResult {
        let key = VerificationKey {
            store: store.clone(),
            object: expected.key.clone(),
            version: expected.provider_version.clone(),
        };
        let expected = expected.clone();
        self.verify_staged(key, async move {
            let proof = store
                .verify_staged_object(&expected.key, &expected.provider_version)
                .await
                .map_err(StagedVerificationError::Storage)?;
            if let Some(rejected) = proof
                .as_ref()
                .and_then(|proof| proof.reject_if_different(&expected))
            {
                return Err(StagedVerificationError::Rejected(Box::new(rejected)));
            }
            Ok(proof)
        })
        .await
    }

    async fn verify_staged(
        &self,
        key: VerificationKey,
        verify: impl Future<Output = Result<Option<StagedObjectVerification>, StagedVerificationError>>
            + Send
            + 'static,
    ) -> VerificationResult {
        let job = {
            let mut jobs = self.staged_verifications.lock().unwrap();
            if let Some(job) = jobs.get(&key) {
                job.clone()
            } else {
                let lease = self
                    .upload(None)
                    .map_err(|_| StagedVerificationError::Unavailable)?;
                if jobs.len() == MAX_STAGED_VERIFICATIONS {
                    // A finished proof can be re-created. Leave active jobs
                    // discoverable even when all HTTP waiters have left.
                    let evict = jobs
                        .iter()
                        .find(|(_, job)| job.borrow().is_some())
                        .map(|(key, _)| key.clone())
                        .ok_or(StagedVerificationError::Unavailable)?;
                    jobs.remove(&evict);
                }
                let (tx, rx) = watch::channel(None);
                let rx = Arc::new(rx);
                jobs.insert(key.clone(), rx.clone());
                let cancel = self.cancel.clone();
                let jobs = Arc::downgrade(&self.staged_verifications);
                let job_key = key.clone();
                let finished = Arc::downgrade(&rx);
                self.tasks.spawn(async move {
                    let result = tokio::select! {
                        _ = cancel.cancelled() => Err(StagedVerificationError::Unavailable),
                        result = tokio::time::timeout(attune_common::sensor_file_delivery::TOKEN_TTL, verify) => {
                            result.map_err(|_| StagedVerificationError::Unavailable)
                                .and_then(|proof| proof.map(|proof| proof.map(Arc::new)))
                        }
                    };
                    let reuse = matches!(&result, Ok(Some(proof)) if proof.can_revalidate());
                    drop(lease);
                    if !reuse {
                        if let Some(jobs) = jobs.upgrade() {
                            remove_verification(&jobs, &job_key, &finished);
                        }
                    }
                    tx.send_replace(Some(result));
                    if reuse {
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = tx.closed() => {}
                                _ = tokio::time::sleep(STAGED_VERIFICATION_REUSE) => {
                                    if let Some(jobs) = jobs.upgrade() {
                                        remove_verification(&jobs, &job_key, &finished);
                                    }
                                }
                            }
                        });
                    }
                });
                rx
            }
        };
        let result = {
            let mut receiver = job.as_ref().clone();
            let ready =
                tokio::time::timeout(STAGED_VERIFICATION_WAIT, receiver.wait_for(Option::is_some))
                    .await
                    .map_err(|_| StagedVerificationError::Unavailable)?;
            match ready {
                Ok(value) => value
                    .as_ref()
                    .expect("verified result initialized")
                    .clone()?,
                Err(_) => {
                    remove_verification(&self.staged_verifications, &key, &Arc::downgrade(&job));
                    return Err(StagedVerificationError::Unavailable);
                }
            }
        };
        if let Some(verification) = &result {
            if let Err(error) =
                tokio::time::timeout(Duration::from_secs(5), verification.ensure_unchanged())
                    .await
                    .map_err(|_| StagedVerificationError::Unavailable)?
            {
                remove_verification(&self.staged_verifications, &key, &Arc::downgrade(&job));
                return Err(StagedVerificationError::Storage(error));
            }
        }
        Ok(result)
    }
    /// Preparation can be canceled and joined; its lease can be handed to the
    /// non-cancelable acknowledged COMMIT owner without releasing admission.
    pub(crate) fn prepare_publication<F, W, T>(
        &self,
        lease: FileUploadLease,
        work: F,
    ) -> JoinHandle<Option<T>>
    where
        F: FnOnce(FileUploadLease) -> W + Send + 'static,
        W: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let cancel = self.cancel.clone();
        self.tasks.spawn(async move {
            tokio::select! { value=work(lease)=>Some(value), _=cancel.cancelled()=>None }
        })
    }

    /// A SQL COMMIT plus local publication must run to acknowledgement even if
    /// its HTTP waiter disconnects or shutdown cancellation begins. The admitted
    /// lease bounds outstanding work; drain joins this tracked critical section.
    pub(crate) fn finish_publication<F, T>(&self, lease: FileUploadLease, work: F) -> JoinHandle<T>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        self.tasks.spawn(async move {
            let _lease = lease;
            work.await
        })
    }

    pub fn begin_shutdown(&self) {
        let mut closed = self.closed.lock().expect("file admission lock poisoned");
        *closed = true;
        self.slots.close();
        self.memory.close();
        self.tasks.close();
        drop(closed);
        self.staged_verifications.lock().unwrap().clear();
    }
    /// Grace expiry cancels and JOINS local work; unresolved native operations
    /// stay durable for provider fencing. Critical COMMIT owners finish rather
    /// than cancel; shutdown joins them too. It does not release evidence pins.
    pub async fn drain(&self, grace: Duration) -> bool {
        self.begin_shutdown();
        if tokio::time::timeout(grace, self.tasks.wait()).await.is_ok() {
            return true;
        }
        self.cancel.cancel();
        self.tasks.wait().await;
        false
    }
}

fn remove_verification(
    jobs: &StagedVerifications,
    key: &VerificationKey,
    receiver: &Weak<VerificationReceiver>,
) {
    let mut jobs = jobs.lock().unwrap();
    if jobs
        .get(key)
        .is_some_and(|job| Weak::ptr_eq(&Arc::downgrade(job), receiver))
    {
        jobs.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_rejected_staged_verifier_preserves_cached_proofs() {
        let transfers = FileTransfers::new(128 * UNIT, 1);
        let root = tempfile::tempdir().unwrap();
        let store: Arc<dyn BlobStore> =
            Arc::new(attune_common::blob_store::FilesystemBlobStore::new(root.path()).unwrap());
        let version = ProviderVersion::from_stored("e:example").unwrap();
        let key = |index| VerificationKey {
            store: store.clone(),
            object: ObjectKey::new(format!("files/{index}")).unwrap(),
            version: version.clone(),
        };
        {
            let mut jobs = transfers.staged_verifications.lock().unwrap();
            for index in 0..MAX_STAGED_VERIFICATIONS {
                let (_, rx) = watch::channel(Some(Ok(None)));
                jobs.insert(key(index), Arc::new(rx));
            }
        }
        let lease = transfers.upload(None).unwrap();
        let outcome = transfers
            .verify_staged(key(MAX_STAGED_VERIFICATIONS), async {
                panic!("no transfer slot")
            })
            .await;
        drop(lease);
        assert!(matches!(outcome, Err(StagedVerificationError::Unavailable)));
        assert_eq!(
            transfers.staged_verifications.lock().unwrap().len(),
            MAX_STAGED_VERIFICATIONS
        );
        assert!(transfers.drain(Duration::from_secs(1)).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_out_staged_verification_is_shared_by_the_next_waiter() {
        let transfers = FileTransfers::new(128 * UNIT, 1);
        let root = tempfile::tempdir().unwrap();
        let key = VerificationKey {
            store: Arc::new(
                attune_common::blob_store::FilesystemBlobStore::new(root.path()).unwrap(),
            ),
            object: ObjectKey::new("files/example").unwrap(),
            version: ProviderVersion::from_stored("e:example").unwrap(),
        };
        let (entered, ready) = tokio::sync::oneshot::channel();
        let (resume, blocked) = tokio::sync::oneshot::channel();
        let first = transfers
            .verify_staged(key.clone(), async {
                entered.send(()).unwrap();
                blocked.await.unwrap();
                Ok(None)
            })
            .await;
        assert!(matches!(first, Err(StagedVerificationError::Unavailable)));
        ready.await.unwrap();
        assert!(transfers.upload(None).is_err());

        let (retried, ()) = tokio::join!(
            transfers.verify_staged(key, async { panic!("verification restarted") }),
            async { resume.send(()).unwrap() }
        );
        assert!(retried.unwrap().is_none());
        assert!(transfers.drain(Duration::from_secs(1)).await);
    }

    #[tokio::test]
    async fn maintenance_uses_shared_resource_slots_and_shutdown_joins_it() {
        let transfers = FileTransfers::new(256 * UNIT, 1);
        let lease = transfers.maintenance().unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let task = transfers.spawn(lease, async move {
            entered_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        entered_rx.await.unwrap();
        drop(task);
        assert!(transfers.maintenance().is_err());
        assert!(transfers.upload(Some(1)).is_err());
        assert!(!transfers.drain(Duration::ZERO).await);
        assert_eq!(transfers.tasks.len(), 0);
        assert!(transfers.maintenance().is_err());
    }
    #[tokio::test]
    async fn socket_handle_drop_is_bounded_and_shutdown_joins_canceled_work() {
        let transfers = FileTransfers::new(128 * UNIT, 1);
        let lease = transfers.upload(Some(1)).unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let handle = transfers.spawn(lease, async move {
            entered_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        entered_rx.await.unwrap();
        drop(handle);
        assert!(
            transfers.upload(Some(1)).is_err(),
            "a disconnected caller cannot create unlimited detached work"
        );
        assert!(!transfers.drain(Duration::ZERO).await);
        assert_eq!(transfers.tasks.len(), 0);
        assert!(transfers.upload(Some(1)).is_err());
    }
    #[tokio::test]
    async fn memory_admission_precedes_buffers_and_successful_jobs_release_ownership() {
        let transfers = FileTransfers::new(64 * UNIT, 4);
        assert!(transfers.upload(Some(64 * UNIT)).is_err());
        let lease = transfers.upload(Some(1)).unwrap();
        assert_eq!(
            transfers.spawn(lease, async { 42 }).await.unwrap(),
            Some(42)
        );
        assert!(transfers.drain(Duration::from_secs(1)).await);
    }
}
