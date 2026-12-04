//! Immutable durable byte storage.

use async_trait::async_trait;
use base64::Engine;
use bytes::Bytes;
use futures::{stream, stream::BoxStream, StreamExt, TryStreamExt};
use hmac::{Hmac, KeyInit, Mac};
use object_store::{
    aws::{AmazonS3, AwsAuthorizer, AwsCredential, S3CopyIfNotExists},
    gcp::GoogleCloudStorage,
    path::Path,
    Attribute, Attributes, CopyMode, CopyOptions, GetOptions, ObjectStore, ObjectStoreExt, PutMode,
    PutMultipartOptions, PutOptions, PutPayloadMut,
};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    future::Future,
    ops::Range,
    path::{Path as StdPath, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::io::ReaderStream;

const DIGEST_METADATA_KEY: &str = "attune-sha256";
const MULTIPART_CHUNK_SIZE: usize = 5 * 1024 * 1024;

/// A producer-controlled byte stream. `put` retains at most one source chunk and one
/// 5 MiB provider part, so producers must also keep individual chunks bounded.
pub type BlobBody = BoxStream<'static, Result<Bytes, BlobStoreError>>;
pub type BlobReader = BoxStream<'static, Result<Bytes, BlobStoreError>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ObjectKey(String);

impl ObjectKey {
    pub fn new(value: impl Into<String>) -> Result<Self, BlobStoreError> {
        let value = value.into();
        Path::parse(&value).map_err(|_| BlobStoreError::InvalidKey(value.clone()))?;
        if value.is_empty() || value.starts_with('/') {
            return Err(BlobStoreError::InvalidKey(value));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderVersion(String);

impl ProviderVersion {
    pub fn from_stored(value: impl Into<String>) -> Result<Self, BlobStoreError> {
        let value = value.into();
        let valid = value
            .strip_prefix("v:")
            .is_some_and(|version| !version.trim().is_empty() && version.trim() != "null")
            || value
                .strip_prefix("e:")
                .is_some_and(|etag| !etag.trim().is_empty());
        if valid {
            Ok(Self(value))
        } else {
            Err(BlobStoreError::InvalidVersion)
        }
    }

    pub fn as_stored(&self) -> &str {
        &self.0
    }

    fn apply(&self, options: GetOptions) -> GetOptions {
        match self.0.split_at(2) {
            ("v:", value) => options.with_version(Some(value)),
            ("e:", value) => options.with_if_match(Some(value)),
            _ => options,
        }
    }

    fn version_id(&self) -> Result<&str, BlobStoreError> {
        self.0
            .strip_prefix("v:")
            .ok_or(BlobStoreError::InvalidVersion)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredObject {
    pub key: ObjectKey,
    pub provider_version: ProviderVersion,
    pub size: u64,
    pub sha256: [u8; 32],
}

/// A mutable upload was hashed outside the publication transaction. On the
/// filesystem the open inode and its shared lock stay with the verification
/// until publication finishes.
pub struct StagedObjectVerification {
    pub object: StoredObject,
    filesystem: Option<FilesystemUploadFence>,
}

struct FilesystemUploadFence {
    _file: tokio::fs::File,
    path: PathBuf,
    snapshot: FilesystemObjectSnapshot,
}

#[derive(Debug, Clone)]
struct FilesystemObjectSnapshot {
    metadata: std::fs::Metadata,
    #[cfg(windows)]
    windows: WindowsFileSnapshot,
}

/// The exact storage observation that failed a staged upload's digest check.
/// The verification handle is released before a conditional retirement can
/// rename the file on Windows.
#[derive(Debug, Clone)]
pub struct RejectedStagedObject {
    object: StoredObject,
    filesystem: Option<FilesystemObjectSnapshot>,
}

impl StagedObjectVerification {
    /// Whether the verified digest can be reused after rechecking the file.
    pub fn can_revalidate(&self) -> bool {
        self.filesystem.is_some()
    }

    pub fn reject_if_different(&self, expected: &StoredObject) -> Option<RejectedStagedObject> {
        (self.object != *expected).then(|| RejectedStagedObject {
            object: self.object.clone(),
            filesystem: self.filesystem.as_ref().map(|fence| fence.snapshot.clone()),
        })
    }

    pub async fn ensure_unchanged(&self) -> Result<(), BlobStoreError> {
        if let Some(fence) = &self.filesystem {
            let metadata = tokio::fs::metadata(&fence.path)
                .await
                .map_err(local_object_error)?;
            if !same_local_object(&fence.snapshot.metadata, &metadata) {
                return Err(BlobStoreError::VersionMismatch);
            }
        }
        Ok(())
    }
}

fn same_local_object(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
        {
            return false;
        }
    }
    same_local_length_and_mtime(before, after)
}

fn same_local_length_and_mtime(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    after.is_file()
        && before.len() == after.len()
        && before
            .modified()
            .ok()
            .zip(after.modified().ok())
            .is_some_and(|(before, after)| before == after)
}

impl FilesystemObjectSnapshot {
    fn read(file: &std::fs::File) -> std::io::Result<Self> {
        Ok(Self {
            metadata: file.metadata()?,
            #[cfg(windows)]
            windows: WindowsFileSnapshot::read(file)?,
        })
    }

    fn unchanged(&self, other: &Self) -> bool {
        #[cfg(windows)]
        if self.windows.change_time != other.windows.change_time {
            return false;
        }
        same_local_object(&self.metadata, &other.metadata) && self.same_file_after_rename(other)
    }

    fn same_file_after_rename(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (self.metadata.dev(), self.metadata.ino())
                != (other.metadata.dev(), other.metadata.ino())
            {
                return false;
            }
        }
        #[cfg(windows)]
        if self.windows.identity != other.windows.identity {
            return false;
        }
        same_local_length_and_mtime(&self.metadata, &other.metadata)
    }
}

#[cfg(windows)]
#[derive(Debug, Clone)]
struct WindowsFileSnapshot {
    identity: (u32, u64),
    change_time: i64,
}

#[cfg(windows)]
impl WindowsFileSnapshot {
    fn read(file: &std::fs::File) -> std::io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FileBasicInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
            BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO,
        };
        let mut identity = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        let mut basic = std::mem::MaybeUninit::<FILE_BASIC_INFO>::uninit();
        // The caller owns the live handle and the OS initializes the records on success.
        unsafe {
            if GetFileInformationByHandle(file.as_raw_handle(), identity.as_mut_ptr()) == 0
                || GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileBasicInfo,
                    basic.as_mut_ptr().cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                ) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let identity = identity.assume_init();
            Ok(Self {
                identity: (
                    identity.dwVolumeSerialNumber,
                    (u64::from(identity.nFileIndexHigh) << 32) | u64::from(identity.nFileIndexLow),
                ),
                change_time: basic.assume_init().ChangeTime,
            })
        }
    }
}

fn local_object_error(error: std::io::Error) -> BlobStoreError {
    if error.kind() == std::io::ErrorKind::NotFound {
        BlobStoreError::NotFound
    } else {
        BlobStoreError::Backend(error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectUploadSpec {
    pub content_length: u64,
    pub sha256: [u8; 32],
    pub content_type: String,
    pub expires_in: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectUploadAuthorization {
    pub url: String,
    pub required_headers: BTreeMap<String, String>,
}

impl DirectUploadAuthorization {
    pub fn uses_https(&self) -> bool {
        reqwest::Url::parse(&self.url).is_ok_and(|url| url.scheme() == "https")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    pub fn new(start: u64, end: u64) -> Result<Self, BlobStoreError> {
        if start >= end {
            return Err(BlobStoreError::InvalidRange);
        }
        Ok(Self { start, end })
    }

    fn as_range(self) -> Range<u64> {
        self.start..self.end
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum BlobStoreError {
    #[error("invalid blob object key: {0}")]
    InvalidKey(String),
    #[error("invalid provider version")]
    InvalidVersion,
    #[error("invalid byte range")]
    InvalidRange,
    #[error("blob already exists")]
    Conflict,
    #[error("blob not found")]
    NotFound,
    #[error("the requested blob version does not match")]
    VersionMismatch,
    #[error("blob SHA-256 digest does not match")]
    DigestMismatch,
    #[error("blob body was interrupted: {0}")]
    Interrupted(String),
    #[error("blob storage operation failed: {0}")]
    Backend(String),
}

#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn preflight(&self) -> Result<(), BlobStoreError>;

    /// Whether a pinned provider version identifies immutable object contents.
    fn has_immutable_versions(&self) -> bool {
        false
    }

    async fn put(
        &self,
        key: &ObjectKey,
        body: BlobBody,
        expected_sha256: [u8; 32],
    ) -> Result<StoredObject, BlobStoreError>;

    /// Protected files are already bounded/encrypted before this call. Publish
    /// with one atomic create-only request, with no random remote multipart
    /// staging. An abandoned key can then be permanently fenced at the provider.
    async fn put_file_atomic(
        &self,
        _key: &ObjectKey,
        _body: BlobBody,
        _size: u64,
        _expected_sha256: [u8; 32],
    ) -> Result<StoredObject, BlobStoreError> {
        Err(BlobStoreError::Backend(
            "Native atomic file PUT is unsupported".into(),
        ))
    }

    async fn authorize_direct_upload(
        &self,
        _key: &ObjectKey,
        _spec: &DirectUploadSpec,
    ) -> Result<Option<DirectUploadAuthorization>, BlobStoreError> {
        Ok(None)
    }

    async fn get(
        &self,
        key: &ObjectKey,
        provider_version: &ProviderVersion,
        range: Option<ByteRange>,
    ) -> Result<BlobReader, BlobStoreError>;

    async fn get_pinned(
        &self,
        key: &ObjectKey,
        expected_version: &ProviderVersion,
        object_size: u64,
        object_sha256: [u8; 32],
        range: Option<ByteRange>,
    ) -> Result<BlobReader, BlobStoreError>;

    async fn head(&self, key: &ObjectKey) -> Result<Option<StoredObject>, BlobStoreError>;

    async fn head_version(
        &self,
        key: &ObjectKey,
        provider_version: &ProviderVersion,
    ) -> Result<Option<StoredObject>, BlobStoreError> {
        let object = self.head(key).await?;
        if object
            .as_ref()
            .is_some_and(|object| object.provider_version != *provider_version)
        {
            return Err(BlobStoreError::VersionMismatch);
        }
        Ok(object)
    }

    /// Check the pinned provider version and return its size without hashing
    /// the body. Storage adapters may use a full lookup as a fallback.
    async fn head_version_size(
        &self,
        key: &ObjectKey,
        version: &ProviderVersion,
    ) -> Result<Option<u64>, BlobStoreError> {
        Ok(self
            .head_version(key, version)
            .await?
            .map(|object| object.size))
    }

    async fn verify_staged_object(
        &self,
        key: &ObjectKey,
        version: &ProviderVersion,
    ) -> Result<Option<StagedObjectVerification>, BlobStoreError> {
        Ok(self
            .head_version(key, version)
            .await?
            .map(|object| StagedObjectVerification {
                object,
                filesystem: None,
            }))
    }

    /// Retire a verified corrupt mutable object. A different observation must
    /// never authorize removing a replacement at the same key.
    async fn retire_rejected_staged_object(
        &self,
        _rejected: &RejectedStagedObject,
        _lease_deadline: Instant,
        _credential_deadline: i64,
    ) -> Result<(), BlobStoreError> {
        Err(BlobStoreError::Backend(
            "Conditional staged object retirement is unsupported".into(),
        ))
    }

    async fn delete(
        &self,
        key: &ObjectKey,
        provider_version: &ProviderVersion,
    ) -> Result<(), BlobStoreError>;
}

/// Native provider observation, not caller-supplied JSON or a runtime grant.
pub struct FilePutSettlement {
    key: ObjectKey,
    token: uuid::Uuid,
    provider: ProviderVersion,
}
impl FilePutSettlement {
    pub fn key(&self) -> &ObjectKey {
        &self.key
    }
    pub fn token(&self) -> uuid::Uuid {
        self.token
    }
    pub fn provider(&self) -> &ProviderVersion {
        &self.provider
    }
}

/// Establish a permanent create-only fence on an abandoned atomic file key.
/// A concurrent/late PUT either wins before the fence and is deleted exactly,
/// or loses to the fence and cannot recreate payload bytes after evidence GC.
/// The sentinel is non-content control storage and must never be collected.
pub async fn settle_atomic_file_put(
    store: &dyn BlobStore,
    key: &ObjectKey,
    token: uuid::Uuid,
) -> Result<FilePutSettlement, BlobStoreError> {
    let marker = Bytes::from(format!(
        "attune-file-put-fence-v1\n{token}\n{}",
        key.as_str()
    ));
    let digest = sha256(&marker);
    for _ in 0..4 {
        if let Some(current) = store.head(key).await? {
            if current.size == marker.len() as u64 && current.sha256 == digest {
                return Ok(FilePutSettlement {
                    key: key.clone(),
                    token,
                    provider: current.provider_version,
                });
            }
            store.delete(key, &current.provider_version).await?;
            match store.head_version(key, &current.provider_version).await {
                Ok(None) => {}
                Err(BlobStoreError::VersionMismatch) => continue,
                Ok(Some(_)) => {
                    return Err(BlobStoreError::Backend(
                        "Exact abandoned file version remains after native deletion".into(),
                    ))
                }
                Err(error) => return Err(error),
            }
        }
        match store
            .put_file_atomic(
                key,
                body_from_bytes(marker.clone()),
                marker.len() as u64,
                digest,
            )
            .await
        {
            Ok(fence) if fence.size == marker.len() as u64 && fence.sha256 == digest => {
                return Ok(FilePutSettlement {
                    key: key.clone(),
                    token,
                    provider: fence.provider_version,
                })
            }
            Ok(_) => return Err(BlobStoreError::DigestMismatch),
            Err(BlobStoreError::Conflict) => continue,
            Err(error) => return Err(error),
        }
    }
    Err(BlobStoreError::Conflict)
}

#[cfg(test)]
mod file_put_settlement_tests {
    use super::*;

    struct FailOneDelete {
        inner: FilesystemBlobStore,
        fail: std::sync::atomic::AtomicBool,
    }
    #[async_trait]
    impl BlobStore for FailOneDelete {
        async fn preflight(&self) -> Result<(), BlobStoreError> {
            self.inner.preflight().await
        }
        async fn put(
            &self,
            key: &ObjectKey,
            body: BlobBody,
            digest: [u8; 32],
        ) -> Result<StoredObject, BlobStoreError> {
            self.inner.put(key, body, digest).await
        }
        async fn put_file_atomic(
            &self,
            key: &ObjectKey,
            body: BlobBody,
            size: u64,
            digest: [u8; 32],
        ) -> Result<StoredObject, BlobStoreError> {
            self.inner.put_file_atomic(key, body, size, digest).await
        }
        async fn get(
            &self,
            key: &ObjectKey,
            version: &ProviderVersion,
            range: Option<ByteRange>,
        ) -> Result<BlobReader, BlobStoreError> {
            self.inner.get(key, version, range).await
        }
        async fn get_pinned(
            &self,
            key: &ObjectKey,
            version: &ProviderVersion,
            size: u64,
            digest: [u8; 32],
            range: Option<ByteRange>,
        ) -> Result<BlobReader, BlobStoreError> {
            self.inner
                .get_pinned(key, version, size, digest, range)
                .await
        }
        async fn head(&self, key: &ObjectKey) -> Result<Option<StoredObject>, BlobStoreError> {
            self.inner.head(key).await
        }
        async fn delete(
            &self,
            key: &ObjectKey,
            version: &ProviderVersion,
        ) -> Result<(), BlobStoreError> {
            if self.fail.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err(BlobStoreError::Conflict);
            }
            self.inner.delete(key, version).await
        }
    }

    #[tokio::test]
    async fn failed_exact_provider_delete_produces_no_settlement_and_retry_removes_actual_payload()
    {
        let directory = tempfile::tempdir().unwrap();
        let store = FailOneDelete {
            inner: FilesystemBlobStore::new(directory.path()).unwrap(),
            fail: std::sync::atomic::AtomicBool::new(true),
        };
        let key = ObjectKey::new("file-settlement/provider-failure").unwrap();
        let payload = Bytes::from_static(b"encrypted bytes must stay owned after failed cleanup");
        let original = store
            .put_file_atomic(
                &key,
                body_from_bytes(payload.clone()),
                payload.len() as u64,
                sha256(&payload),
            )
            .await
            .unwrap();
        let token = uuid::Uuid::new_v4();
        assert!(settle_atomic_file_put(&store, &key, token).await.is_err());
        assert_eq!(store.head(&key).await.unwrap().unwrap(), original);
        let settled = settle_atomic_file_put(&store, &key, token).await.unwrap();
        assert_ne!(settled.provider(), &original.provider_version);
        assert_eq!(
            &store.head(&key).await.unwrap().unwrap().provider_version,
            settled.provider()
        );
    }

    #[tokio::test]
    async fn late_atomic_put_cannot_resurrect_payload_after_provider_fence() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(FilesystemBlobStore::new(directory.path()).unwrap());
        let key = ObjectKey::new("file-settlement/late").unwrap();
        let payload = Bytes::from_static(b"ciphertext belonging to the retired file");
        let size = payload.len() as u64;
        let digest = sha256(&payload);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let body = stream::once(async move {
            entered_tx.send(()).unwrap();
            resume_rx.await.unwrap();
            Ok(payload)
        })
        .boxed();
        let writer_store = store.clone();
        let writer_key = key.clone();
        let writer = tokio::spawn(async move {
            writer_store
                .put_file_atomic(&writer_key, body, size, digest)
                .await
        });
        entered_rx.await.unwrap();
        let token = uuid::Uuid::new_v4();
        let settled = settle_atomic_file_put(store.as_ref(), &key, token)
            .await
            .unwrap();
        resume_tx.send(()).unwrap();
        assert!(matches!(
            writer.await.unwrap(),
            Err(BlobStoreError::Conflict)
        ));
        let current = store.head(&key).await.unwrap().unwrap();
        assert_eq!(current.provider_version, *settled.provider());
        assert_ne!(current.sha256, digest);
    }

    #[tokio::test]
    async fn restart_after_native_fence_before_receipt_reuses_exact_fence_provider() {
        let directory = tempfile::tempdir().unwrap();
        let store = FilesystemBlobStore::new(directory.path()).unwrap();
        let key = ObjectKey::new("file-settlement/restart").unwrap();
        let payload = Bytes::from_static(b"completed native PUT whose DB response was lost");
        let old = store
            .put_file_atomic(
                &key,
                body_from_bytes(payload.clone()),
                payload.len() as u64,
                sha256(&payload),
            )
            .await
            .unwrap();
        let token = uuid::Uuid::new_v4();
        let first = settle_atomic_file_put(&store, &key, token).await.unwrap();
        // Drop the native observation as a crash would, then reopen the backend.
        let expected = first.provider().clone();
        drop(first);
        drop(store);
        let restarted = FilesystemBlobStore::new(directory.path()).unwrap();
        let second = settle_atomic_file_put(&restarted, &key, token)
            .await
            .unwrap();
        assert_eq!(second.provider(), &expected);
        assert!(matches!(
            restarted.head_version(&key, &old.provider_version).await,
            Ok(None) | Err(BlobStoreError::VersionMismatch)
        ));
    }
}

pub fn from_config(
    config: &crate::config::BlobStorageConfig,
) -> Result<Arc<dyn BlobStore>, BlobStoreError> {
    use crate::config::BlobStorageConfig;
    match config {
        BlobStorageConfig::Filesystem { root } => Ok(Arc::new(FilesystemBlobStore::new(root)?)),
        BlobStorageConfig::S3 {
            bucket,
            region,
            prefix,
            endpoint,
            kms_key,
        } => Ok(Arc::new(S3BlobStore::new(
            bucket,
            region,
            prefix,
            endpoint.as_deref(),
            kms_key.as_deref(),
        )?)),
        BlobStorageConfig::Gcs {
            bucket,
            prefix,
            endpoint,
        } => Ok(Arc::new(GcsBlobStore::new(
            bucket,
            prefix,
            endpoint.as_deref(),
        )?)),
    }
}

pub fn body_from_bytes(bytes: Bytes) -> BlobBody {
    stream::once(async move { Ok(bytes) }).boxed()
}

pub async fn body_from_file(path: impl AsRef<StdPath>) -> Result<BlobBody, BlobStoreError> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|error| BlobStoreError::Backend(error.to_string()))?;
    Ok(ReaderStream::with_capacity(file, 64 * 1024)
        .map(|result| result.map_err(|error| BlobStoreError::Interrupted(error.to_string())))
        .boxed())
}

pub async fn hash_file(path: impl AsRef<StdPath>) -> Result<(u64, [u8; 32]), BlobStoreError> {
    hash_body(body_from_file(path).await?, || {}).await
}

pub(crate) async fn hash_body(
    mut body: impl futures::Stream<Item = Result<Bytes, BlobStoreError>> + Unpin,
    mut on_chunk: impl FnMut(),
) -> Result<(u64, [u8; 32]), BlobStoreError> {
    let mut size = 0_u64;
    let mut hasher = Sha256::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        size = size
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| BlobStoreError::Backend("blob size overflow".into()))?;
        hasher.update(chunk);
        on_chunk();
    }
    Ok((size, hasher.finalize().into()))
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub fn verify_reader(
    source: BlobReader,
    expected_size: u64,
    expected_digest: Option<[u8; 32]>,
) -> BlobReader {
    stream::try_unfold(
        (source, Sha256::new(), 0_u64, false),
        move |(mut source, mut hasher, mut size, done)| async move {
            if done {
                return Ok(None);
            }
            match source.next().await {
                Some(Ok(chunk)) => {
                    size = size
                        .checked_add(chunk.len() as u64)
                        .ok_or_else(|| BlobStoreError::Backend("blob size overflow".into()))?;
                    if expected_digest.is_some() {
                        hasher.update(&chunk);
                    }
                    Ok(Some((chunk, (source, hasher, size, false))))
                }
                Some(Err(error)) => Err(error),
                None if size != expected_size => Err(BlobStoreError::Interrupted(format!(
                    "expected {expected_size} bytes, received {size}"
                ))),
                None if expected_digest
                    .is_some_and(|expected| <[u8; 32]>::from(hasher.finalize()) != expected) =>
                {
                    Err(BlobStoreError::DigestMismatch)
                }
                None => Ok(Some((Bytes::new(), (source, Sha256::new(), size, true)))),
            }
        },
    )
    .filter(|result| futures::future::ready(!matches!(result, Ok(bytes) if bytes.is_empty())))
    .boxed()
}

struct ObjectStoreBlobStore {
    store: Arc<dyn ObjectStore>,
    prefix: String,
    metadata_supported: bool,
    require_provider_version: bool,
}

impl ObjectStoreBlobStore {
    fn new(
        store: Arc<dyn ObjectStore>,
        prefix: &str,
        metadata_supported: bool,
        require_provider_version: bool,
    ) -> Self {
        Self {
            store,
            prefix: prefix.trim_matches('/').to_string(),
            metadata_supported,
            require_provider_version,
        }
    }

    fn path(&self, key: &ObjectKey) -> Result<Path, BlobStoreError> {
        let value = if self.prefix.is_empty() {
            key.as_str().to_string()
        } else {
            format!("{}/{}", self.prefix, key.as_str())
        };
        Path::parse(value).map_err(|error| BlobStoreError::InvalidKey(error.to_string()))
    }

    async fn put_with_publication_lock<G: Send>(
        &self,
        key: &ObjectKey,
        mut body: BlobBody,
        expected_sha256: [u8; 32],
        publication_lock: impl Future<Output = G> + Send,
    ) -> Result<StoredObject, BlobStoreError> {
        let path = self.path(key)?;
        let staging_path = Path::parse(format!(".attune-upload/{}", rand::random::<u64>()))
            .map_err(|error| BlobStoreError::InvalidKey(error.to_string()))?;
        let mut attributes = Attributes::new();
        if self.metadata_supported {
            attributes.insert(
                Attribute::Metadata(Cow::Borrowed(DIGEST_METADATA_KEY)),
                encode_digest(&expected_sha256).into(),
            );
        }
        let mut upload = self
            .store
            .put_multipart_opts(
                &staging_path,
                PutMultipartOptions {
                    attributes,
                    ..Default::default()
                },
            )
            .await
            .map_err(map_backend_error)?;
        let mut part = PutPayloadMut::new();
        let mut hasher = Sha256::new();
        let mut size = 0_u64;
        while let Some(chunk) = body.next().await {
            let mut chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    let _ = upload.abort().await;
                    return Err(BlobStoreError::Interrupted(error.to_string()));
                }
            };
            hasher.update(&chunk);
            size = match size.checked_add(chunk.len() as u64) {
                Some(size) => size,
                None => {
                    let _ = upload.abort().await;
                    return Err(BlobStoreError::Backend("blob size overflow".into()));
                }
            };
            while !chunk.is_empty() {
                let remaining = MULTIPART_CHUNK_SIZE - part.content_length();
                part.push(chunk.split_to(chunk.len().min(remaining)));
                if part.content_length() == MULTIPART_CHUNK_SIZE {
                    let payload = std::mem::take(&mut part).into();
                    if let Err(error) = upload.put_part(payload).await {
                        let _ = upload.abort().await;
                        return Err(map_backend_error(error));
                    }
                }
            }
        }
        let actual_sha256: [u8; 32] = hasher.finalize().into();
        if actual_sha256 != expected_sha256 {
            let _ = upload.abort().await;
            return Err(BlobStoreError::DigestMismatch);
        }
        if !part.is_empty() || size == 0 {
            if let Err(error) = upload.put_part(part.into()).await {
                let _ = upload.abort().await;
                return Err(map_backend_error(error));
            }
        }
        // A filesystem delete moves the final key to quarantine. Coordinate
        // with it after validating the body. While waiting, the multipart
        // upload still owns its temporary file and removes it if dropped.
        let publication = publication_lock.await;
        if let Err(error) = upload.complete().await {
            let _ = upload.abort().await;
            return Err(map_backend_error(error));
        }
        let copy_result = self
            .store
            .copy_opts(
                &staging_path,
                &path,
                CopyOptions {
                    mode: CopyMode::Create,
                    ..Default::default()
                },
            )
            .await;
        // A successful create-only copy installs the staged bytes. The body
        // was already hashed, so capture only the installed identity and size
        // while publication is serialized.
        let installed = if copy_result.is_ok() {
            self.store
                .head(&path)
                .await
                .map_err(map_backend_error)
                .and_then(|metadata| {
                    if metadata.size != size {
                        return Err(BlobStoreError::VersionMismatch);
                    }
                    let provider_version =
                        provider_version(&metadata, self.require_provider_version).ok_or_else(
                            || {
                                BlobStoreError::Backend(
                                    "provider did not return an object version or ETag".into(),
                                )
                            },
                        )?;
                    Ok(StoredObject {
                        key: key.clone(),
                        provider_version,
                        size,
                        sha256: actual_sha256,
                    })
                })
        } else {
            Err(BlobStoreError::NotFound)
        };
        drop(publication);
        let _ = self.store.delete(&staging_path).await;
        match copy_result {
            Ok(()) => installed,
            Err(object_store::Error::AlreadyExists { .. })
            | Err(object_store::Error::Precondition { .. }) => Err(BlobStoreError::Conflict),
            Err(error) => self
                .reconcile_unknown_write(key, size, actual_sha256)
                .await?
                .ok_or_else(|| map_backend_error(error)),
        }
    }

    async fn metadata_from_result(
        &self,
        key: &ObjectKey,
        result: object_store::GetResult,
        options: GetOptions,
    ) -> Result<StoredObject, BlobStoreError> {
        let version =
            provider_version(&result.meta, self.require_provider_version).ok_or_else(|| {
                BlobStoreError::Backend("provider did not return an object version or ETag".into())
            })?;
        let size = result.meta.size;
        let digest = match result
            .attributes
            .get(&Attribute::Metadata(Cow::Borrowed(DIGEST_METADATA_KEY)))
        {
            Some(value) => decode_digest(value.as_ref())?,
            None => {
                let mut stream = self
                    .store
                    .get_opts(&self.path(key)?, version.apply(options.with_head(false)))
                    .await
                    .map_err(map_backend_error)?
                    .into_stream();
                let mut hasher = Sha256::new();
                while let Some(chunk) = stream.next().await {
                    hasher.update(chunk.map_err(map_backend_error)?);
                }
                hasher.finalize().into()
            }
        };
        Ok(StoredObject {
            key: key.clone(),
            provider_version: version,
            size,
            sha256: digest,
        })
    }

    async fn reconcile_unknown_write(
        &self,
        key: &ObjectKey,
        size: u64,
        digest: [u8; 32],
    ) -> Result<Option<StoredObject>, BlobStoreError> {
        let Some(object) = self.head(key).await? else {
            return Ok(None);
        };
        Ok((object.size == size && object.sha256 == digest).then_some(object))
    }

    async fn get_pinned(
        &self,
        key: &ObjectKey,
        expected_version: &ProviderVersion,
        object_size: u64,
        object_sha256: [u8; 32],
        range: Option<ByteRange>,
    ) -> Result<BlobReader, BlobStoreError> {
        let mut options = expected_version.apply(GetOptions::new());
        if let Some(range) = range {
            options = options.with_range(Some(range.as_range()));
        }
        let result = self
            .store
            .get_opts(&self.path(key)?, options)
            .await
            .map_err(map_backend_error)?;
        let actual_version = provider_version(&result.meta, self.require_provider_version)
            .ok_or_else(|| {
                BlobStoreError::Backend("provider did not return an object version or ETag".into())
            })?;
        if actual_version != *expected_version {
            return Err(BlobStoreError::VersionMismatch);
        }
        if result.meta.size != object_size {
            return Err(BlobStoreError::Interrupted(format!(
                "expected object length {object_size}, provider reported {}",
                result.meta.size
            )));
        }
        let expected_size = range
            .map(|range| range.end - range.start)
            .unwrap_or(object_size);
        let expected_digest = range.is_none().then_some(object_sha256);
        let source = result
            .into_stream()
            .map(|result| result.map_err(map_backend_error))
            .boxed();
        Ok(verify_reader(source, expected_size, expected_digest))
    }
}

#[async_trait]
impl BlobStore for ObjectStoreBlobStore {
    fn has_immutable_versions(&self) -> bool {
        self.require_provider_version
    }

    async fn preflight(&self) -> Result<(), BlobStoreError> {
        preflight_exact_operations(
            self,
            "object store",
            "configured storage",
            "check storage access",
        )
        .await
    }

    async fn put(
        &self,
        key: &ObjectKey,
        body: BlobBody,
        expected_sha256: [u8; 32],
    ) -> Result<StoredObject, BlobStoreError> {
        self.put_with_publication_lock(key, body, expected_sha256, std::future::ready(()))
            .await
    }

    async fn put_file_atomic(
        &self,
        key: &ObjectKey,
        mut body: BlobBody,
        size: u64,
        expected_sha256: [u8; 32],
    ) -> Result<StoredObject, BlobStoreError> {
        let mut payload = PutPayloadMut::new();
        let mut hasher = Sha256::new();
        let mut count = 0_u64;
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            count = count
                .checked_add(chunk.len() as u64)
                .ok_or(BlobStoreError::DigestMismatch)?;
            if count > size {
                return Err(BlobStoreError::DigestMismatch);
            }
            hasher.update(&chunk);
            payload.push(chunk);
        }
        if count != size || <[u8; 32]>::from(hasher.finalize()) != expected_sha256 {
            return Err(BlobStoreError::DigestMismatch);
        }
        let mut attributes = Attributes::new();
        if self.metadata_supported {
            attributes.insert(
                Attribute::Metadata(Cow::Borrowed(DIGEST_METADATA_KEY)),
                encode_digest(&expected_sha256).into(),
            );
        }
        let mut options = PutOptions::from(attributes);
        options.mode = PutMode::Create;
        self.store
            .put_opts(&self.path(key)?, payload.into(), options)
            .await
            .map_err(|error| match error {
                object_store::Error::AlreadyExists { .. }
                | object_store::Error::Precondition { .. } => BlobStoreError::Conflict,
                error => map_backend_error(error),
            })?;
        let object = self.head(key).await?.ok_or(BlobStoreError::NotFound)?;
        if object.size != size || object.sha256 != expected_sha256 {
            return Err(BlobStoreError::DigestMismatch);
        }
        Ok(object)
    }

    async fn get(
        &self,
        key: &ObjectKey,
        provider_version: &ProviderVersion,
        range: Option<ByteRange>,
    ) -> Result<BlobReader, BlobStoreError> {
        let expected = self.head(key).await?.ok_or(BlobStoreError::NotFound)?;
        if &expected.provider_version != provider_version {
            return Err(BlobStoreError::VersionMismatch);
        }
        self.get_pinned(key, provider_version, expected.size, expected.sha256, range)
            .await
    }

    async fn get_pinned(
        &self,
        key: &ObjectKey,
        provider_version: &ProviderVersion,
        object_size: u64,
        object_sha256: [u8; 32],
        range: Option<ByteRange>,
    ) -> Result<BlobReader, BlobStoreError> {
        ObjectStoreBlobStore::get_pinned(
            self,
            key,
            provider_version,
            object_size,
            object_sha256,
            range,
        )
        .await
    }

    async fn head(&self, key: &ObjectKey) -> Result<Option<StoredObject>, BlobStoreError> {
        let options = GetOptions::new().with_head(true);
        let result = match self.store.get_opts(&self.path(key)?, options.clone()).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(map_backend_error(error)),
        };
        self.metadata_from_result(key, result, options)
            .await
            .map(Some)
    }

    async fn head_version(
        &self,
        key: &ObjectKey,
        provider_version: &ProviderVersion,
    ) -> Result<Option<StoredObject>, BlobStoreError> {
        let options = provider_version.apply(GetOptions::new().with_head(true));
        let result = match self.store.get_opts(&self.path(key)?, options.clone()).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(map_backend_error(error)),
        };
        let object = self.metadata_from_result(key, result, options).await?;
        if object.provider_version != *provider_version {
            return Err(BlobStoreError::VersionMismatch);
        }
        Ok(Some(object))
    }

    async fn head_version_size(
        &self,
        key: &ObjectKey,
        version: &ProviderVersion,
    ) -> Result<Option<u64>, BlobStoreError> {
        let options = version.apply(GetOptions::new().with_head(true));
        let result = match self.store.get_opts(&self.path(key)?, options).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(map_backend_error(error)),
        };
        if provider_version(&result.meta, self.require_provider_version).as_ref() != Some(version) {
            return Err(BlobStoreError::VersionMismatch);
        }
        Ok(Some(result.meta.size))
    }

    async fn delete(
        &self,
        key: &ObjectKey,
        provider_version: &ProviderVersion,
    ) -> Result<(), BlobStoreError> {
        let options = provider_version.apply(GetOptions::new().with_head(true));
        match self.store.get_opts(&self.path(key)?, options).await {
            Ok(_) => {}
            Err(object_store::Error::NotFound { .. }) => return Ok(()),
            Err(error) => return Err(map_backend_error(error)),
        }
        match self.store.delete(&self.path(key)?).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(error) => Err(map_backend_error(error)),
        }
    }
}

pub struct FilesystemBlobStore {
    inner: ObjectStoreBlobStore,
    root: PathBuf,
    mutation_lock: tokio::sync::Mutex<()>,
}

impl FilesystemBlobStore {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, BlobStoreError> {
        let root = root.into();
        std::fs::create_dir_all(&root)
            .map_err(|error| BlobStoreError::Backend(error.to_string()))?;
        let store = object_store::local::LocalFileSystem::new_with_prefix(&root)
            .map_err(map_backend_error)?;
        Ok(Self {
            inner: ObjectStoreBlobStore::new(Arc::new(store), "", false, false),
            root,
            mutation_lock: tokio::sync::Mutex::new(()),
        })
    }

    async fn verify_installed_object(
        &self,
        expected: StoredObject,
    ) -> Result<StoredObject, BlobStoreError> {
        // The process-local publication mutex cannot fence a second store
        // instance. Hash the exact observed file after releasing that mutex.
        let verification = self
            .verify_staged_object(&expected.key, &expected.provider_version)
            .await?
            .ok_or(BlobStoreError::NotFound)?;
        if verification.object != expected {
            return Err(BlobStoreError::DigestMismatch);
        }
        Ok(verification.object)
    }
}

pub struct S3BlobStore {
    inner: ObjectStoreBlobStore,
    native: Option<S3NativeDelete>,
}

struct S3NativeDelete {
    store: AmazonS3,
    bucket: String,
    region: String,
    kms_key: Option<String>,
    client: reqwest::Client,
}

impl S3BlobStore {
    pub fn new(
        bucket: &str,
        region: &str,
        prefix: &str,
        endpoint: Option<&str>,
        kms_key: Option<&str>,
    ) -> Result<Self, BlobStoreError> {
        let mut builder = object_store::aws::AmazonS3Builder::from_env()
            .with_bucket_name(bucket)
            .with_region(region)
            .with_copy_if_not_exists(S3CopyIfNotExists::Multipart);
        if let Some(endpoint) = endpoint {
            builder = builder
                .with_endpoint(endpoint)
                .with_allow_http(endpoint.starts_with("http://"));
        }
        if let Some(kms_key) = kms_key {
            builder = builder.with_sse_kms_encryption(kms_key);
        }
        let store = builder.build().map_err(map_backend_error)?;
        Ok(Self {
            inner: ObjectStoreBlobStore::new(Arc::new(store.clone()), prefix, true, true),
            native: Some(S3NativeDelete {
                store,
                bucket: bucket.to_string(),
                region: region.to_string(),
                kms_key: kms_key.map(str::to_string),
                client: reqwest::Client::new(),
            }),
        })
    }

    #[cfg(test)]
    fn with_store(store: Arc<dyn ObjectStore>, prefix: &str) -> Self {
        Self {
            inner: ObjectStoreBlobStore::new(store, prefix, true, true),
            native: None,
        }
    }

    async fn preflight_check(&self) -> Result<(), BlobStoreError> {
        let bucket = match &self.native {
            Some(native) => {
                native.check_bucket_versioning().await?;
                native.bucket.clone()
            }
            None => "test bucket".to_string(),
        };
        preflight_exact_operations(
            self,
            "S3",
            &bucket,
            "enable bucket versioning and grant the API identity object create, versioned read, and versioned delete access",
        )
        .await
    }

    async fn authorize_direct_upload(
        &self,
        key: &ObjectKey,
        spec: &DirectUploadSpec,
    ) -> Result<Option<DirectUploadAuthorization>, BlobStoreError> {
        match &self.native {
            Some(native) => native
                .authorize_direct_upload(&self.inner.path(key)?, spec)
                .await
                .map(Some),
            None => Ok(None),
        }
    }
}

pub struct GcsBlobStore {
    inner: ObjectStoreBlobStore,
    native: Option<GcsNativeDelete>,
}

struct GcsNativeDelete {
    store: GoogleCloudStorage,
    bucket: String,
    base_url: String,
    client: reqwest::Client,
}

impl GcsBlobStore {
    pub fn new(bucket: &str, prefix: &str, endpoint: Option<&str>) -> Result<Self, BlobStoreError> {
        let mut builder =
            object_store::gcp::GoogleCloudStorageBuilder::from_env().with_bucket_name(bucket);
        if let Some(endpoint) = endpoint {
            builder = builder.with_base_url(endpoint);
        }
        let store = builder.build().map_err(map_backend_error)?;
        Ok(Self {
            inner: ObjectStoreBlobStore::new(Arc::new(store.clone()), prefix, true, true),
            native: Some(GcsNativeDelete {
                store,
                bucket: bucket.to_string(),
                base_url: endpoint
                    .unwrap_or("https://storage.googleapis.com")
                    .trim_end_matches('/')
                    .to_string(),
                client: reqwest::Client::new(),
            }),
        })
    }

    #[cfg(test)]
    fn with_store(store: Arc<dyn ObjectStore>, prefix: &str) -> Self {
        Self {
            inner: ObjectStoreBlobStore::new(store, prefix, true, true),
            native: None,
        }
    }

    async fn preflight_check(&self) -> Result<(), BlobStoreError> {
        let bucket = self
            .native
            .as_ref()
            .map(|native| native.bucket.as_str())
            .unwrap_or("test bucket");
        preflight_exact_operations(
            self,
            "GCS",
            bucket,
            "grant the API identity generation-aware object create, read, and delete access",
        )
        .await
    }

    async fn authorize_direct_upload(
        &self,
        _key: &ObjectKey,
        _spec: &DirectUploadSpec,
    ) -> Result<Option<DirectUploadAuthorization>, BlobStoreError> {
        Ok(None)
    }
}

#[async_trait]
impl BlobStore for FilesystemBlobStore {
    async fn preflight(&self) -> Result<(), BlobStoreError> {
        preflight_exact_operations(
            self,
            "filesystem",
            &self.root.display().to_string(),
            "make the directory writable by the API process",
        )
        .await
    }

    async fn put(
        &self,
        key: &ObjectKey,
        body: BlobBody,
        expected_sha256: [u8; 32],
    ) -> Result<StoredObject, BlobStoreError> {
        let installed = self
            .inner
            .put_with_publication_lock(key, body, expected_sha256, self.mutation_lock.lock())
            .await?;
        self.verify_installed_object(installed).await
    }

    async fn put_file_atomic(
        &self,
        key: &ObjectKey,
        body: BlobBody,
        size: u64,
        digest: [u8; 32],
    ) -> Result<StoredObject, BlobStoreError> {
        // The provider's create-only operation is the cross-process arbiter.
        // Never hold the process mutex while waiting for producer/body EOF;
        // recovery must be able to fence a canceled or stalled producer.
        self.inner.put_file_atomic(key, body, size, digest).await
    }

    async fn get(
        &self,
        key: &ObjectKey,
        version: &ProviderVersion,
        range: Option<ByteRange>,
    ) -> Result<BlobReader, BlobStoreError> {
        self.inner.get(key, version, range).await
    }

    async fn get_pinned(
        &self,
        key: &ObjectKey,
        version: &ProviderVersion,
        object_size: u64,
        object_sha256: [u8; 32],
        range: Option<ByteRange>,
    ) -> Result<BlobReader, BlobStoreError> {
        self.inner
            .get_pinned(key, version, object_size, object_sha256, range)
            .await
    }

    async fn head(&self, key: &ObjectKey) -> Result<Option<StoredObject>, BlobStoreError> {
        self.inner.head(key).await
    }

    async fn head_version(
        &self,
        key: &ObjectKey,
        version: &ProviderVersion,
    ) -> Result<Option<StoredObject>, BlobStoreError> {
        self.inner.head_version(key, version).await
    }

    async fn head_version_size(
        &self,
        key: &ObjectKey,
        version: &ProviderVersion,
    ) -> Result<Option<u64>, BlobStoreError> {
        self.inner.head_version_size(key, version).await
    }

    async fn verify_staged_object(
        &self,
        key: &ObjectKey,
        version: &ProviderVersion,
    ) -> Result<Option<StagedObjectVerification>, BlobStoreError> {
        let path = self.root.join(key.as_str());
        let open_path = path.clone();
        let (mut file, snapshot) = match tokio::task::spawn_blocking(move || {
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
                // Keep the name and bytes bound to the verified handle until
                // the publication transaction releases it.
                options.share_mode(FILE_SHARE_READ);
            }
            let file = options.open(open_path)?;
            file.try_lock_shared().map_err(std::io::Error::from)?;
            let snapshot = FilesystemObjectSnapshot::read(&file)?;
            Ok::<_, std::io::Error>((file, snapshot))
        })
        .await
        .map_err(|error| BlobStoreError::Backend(error.to_string()))?
        {
            Ok((file, snapshot)) => (tokio::fs::File::from_std(file), snapshot),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(local_object_error(error)),
        };
        if !snapshot.metadata.is_file() {
            return Err(BlobStoreError::VersionMismatch);
        }
        let body = ReaderStream::with_capacity(&mut file, 64 * 1024)
            .map(|chunk| chunk.map_err(|error| BlobStoreError::Interrupted(error.to_string())));
        let (size, sha256) = hash_body(body, || {}).await?;
        let verification = StagedObjectVerification {
            object: StoredObject {
                key: key.clone(),
                provider_version: version.clone(),
                size,
                sha256,
            },
            filesystem: Some(FilesystemUploadFence {
                _file: file,
                path,
                snapshot,
            }),
        };
        verification.ensure_unchanged().await?;
        if self.head_version_size(key, version).await? != Some(size) {
            return Err(BlobStoreError::VersionMismatch);
        }
        Ok(Some(verification))
    }

    async fn retire_rejected_staged_object(
        &self,
        rejected: &RejectedStagedObject,
        lease_deadline: Instant,
        credential_deadline: i64,
    ) -> Result<(), BlobStoreError> {
        let snapshot = rejected.filesystem.clone().ok_or_else(|| {
            BlobStoreError::Backend(
                "Conditional retirement requires a filesystem observation".into(),
            )
        })?;
        let source = self.root.join(rejected.object.key.as_str());
        let lock_wait = lease_deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(5));
        let _guard = tokio::time::timeout(lock_wait, self.mutation_lock.lock())
            .await
            .map_err(|_| BlobStoreError::Backend("Filesystem retirement lock timed out".into()))?;
        // The caller joins this operation under its database publication fences.
        // Keep the rename, identity check, and removal together even if the
        // initiating request disconnects.
        tokio::task::spawn_blocking(move || {
            retire_local_observation(&source, &snapshot, lease_deadline, credential_deadline)
        })
        .await
        .map_err(|error| BlobStoreError::Backend(error.to_string()))?
    }

    async fn delete(
        &self,
        key: &ObjectKey,
        version: &ProviderVersion,
    ) -> Result<(), BlobStoreError> {
        let _guard = self.mutation_lock.lock().await;
        let source = self.root.join(key.as_str());
        let quarantine_name = format!(".attune-delete-{}", rand::random::<u64>());
        let quarantine = source.with_file_name(&quarantine_name);
        match tokio::fs::rename(&source, &quarantine).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(BlobStoreError::Backend(error.to_string())),
        }

        let quarantine_key = ObjectKey::new(
            key.as_str()
                .rsplit_once('/')
                .map(|(parent, _)| format!("{parent}/{quarantine_name}"))
                .unwrap_or(quarantine_name),
        )?;
        let quarantined_version = self
            .inner
            .head(&quarantine_key)
            .await?
            .ok_or_else(|| BlobStoreError::Backend("quarantined blob disappeared".into()))?
            .provider_version;
        if quarantined_version != *version {
            match tokio::fs::hard_link(&quarantine, &source).await {
                Ok(()) => {
                    tokio::fs::remove_file(&quarantine)
                        .await
                        .map_err(|error| BlobStoreError::Backend(error.to_string()))?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(BlobStoreError::VersionMismatch);
                }
                Err(error) => return Err(BlobStoreError::Backend(error.to_string())),
            }
            return Err(BlobStoreError::VersionMismatch);
        }
        tokio::fs::remove_file(quarantine)
            .await
            .map_err(|error| BlobStoreError::Backend(error.to_string()))
    }
}

fn retire_local_observation(
    source: &StdPath,
    rejected: &FilesystemObjectSnapshot,
    lease_deadline: Instant,
    credential_deadline: i64,
) -> Result<(), BlobStoreError> {
    let open = |path: &StdPath| {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
            // Keep the reopened file pinned and exclude writers while still
            // permitting the quarantine rename and delete on our own handles.
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
        }
        options.open(path)
    };
    let file = match open(source) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(local_object_error(error)),
    };
    #[cfg(unix)]
    file.try_lock_shared()
        .map_err(std::io::Error::from)
        .map_err(local_object_error)?;
    let current = FilesystemObjectSnapshot::read(&file).map_err(local_object_error)?;
    if !rejected.unchanged(&current) {
        return Err(BlobStoreError::VersionMismatch);
    }
    let quarantine = source.with_file_name(format!(".attune-delete-{}", rand::random::<u64>()));
    if lease_deadline <= Instant::now() || credential_deadline <= chrono::Utc::now().timestamp() {
        return Err(BlobStoreError::Interrupted(
            "Staged receipt retirement authority expired".into(),
        ));
    }
    match std::fs::rename(source, &quarantine) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(local_object_error(error)),
    }
    let moved = open(&quarantine).and_then(|file| FilesystemObjectSnapshot::read(&file));
    if !moved.is_ok_and(|moved| current.same_file_after_rename(&moved)) {
        // A second store instance changed the path between opening and
        // renaming. Restore the moved file only if no newer object owns it.
        match std::fs::hard_link(&quarantine, source) {
            Ok(()) => std::fs::remove_file(quarantine).map_err(local_object_error)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(local_object_error(error)),
        }
        return Err(BlobStoreError::VersionMismatch);
    }
    std::fs::remove_file(quarantine).map_err(local_object_error)
}

macro_rules! delegate_cloud_blob_store {
    ($store:ty) => {
        #[async_trait]
        impl BlobStore for $store {
            fn has_immutable_versions(&self) -> bool {
                self.inner.has_immutable_versions()
            }

            async fn preflight(&self) -> Result<(), BlobStoreError> {
                self.preflight_check().await
            }

            async fn put(
                &self,
                key: &ObjectKey,
                body: BlobBody,
                expected_sha256: [u8; 32],
            ) -> Result<StoredObject, BlobStoreError> {
                self.inner.put(key, body, expected_sha256).await
            }

            async fn put_file_atomic(
                &self,
                key: &ObjectKey,
                body: BlobBody,
                size: u64,
                digest: [u8; 32],
            ) -> Result<StoredObject, BlobStoreError> {
                match &self.native {
                    Some(native) => {
                        native
                            .put_file_stream(&self.inner.path(key)?, body, size, digest)
                            .await?;
                        let object = self
                            .inner
                            .head(key)
                            .await?
                            .ok_or(BlobStoreError::NotFound)?;
                        if object.size != size || object.sha256 != digest {
                            return Err(BlobStoreError::DigestMismatch);
                        }
                        Ok(object)
                    }
                    None => self.inner.put_file_atomic(key, body, size, digest).await,
                }
            }

            async fn authorize_direct_upload(
                &self,
                key: &ObjectKey,
                spec: &DirectUploadSpec,
            ) -> Result<Option<DirectUploadAuthorization>, BlobStoreError> {
                self.authorize_direct_upload(key, spec).await
            }

            async fn get(
                &self,
                key: &ObjectKey,
                version: &ProviderVersion,
                range: Option<ByteRange>,
            ) -> Result<BlobReader, BlobStoreError> {
                self.inner.get(key, version, range).await
            }

            async fn get_pinned(
                &self,
                key: &ObjectKey,
                version: &ProviderVersion,
                object_size: u64,
                object_sha256: [u8; 32],
                range: Option<ByteRange>,
            ) -> Result<BlobReader, BlobStoreError> {
                self.inner
                    .get_pinned(key, version, object_size, object_sha256, range)
                    .await
            }

            async fn head(&self, key: &ObjectKey) -> Result<Option<StoredObject>, BlobStoreError> {
                self.inner.head(key).await
            }

            async fn head_version(
                &self,
                key: &ObjectKey,
                version: &ProviderVersion,
            ) -> Result<Option<StoredObject>, BlobStoreError> {
                self.inner.head_version(key, version).await
            }

            async fn head_version_size(
                &self,
                key: &ObjectKey,
                version: &ProviderVersion,
            ) -> Result<Option<u64>, BlobStoreError> {
                self.inner.head_version_size(key, version).await
            }

            async fn delete(
                &self,
                key: &ObjectKey,
                version: &ProviderVersion,
            ) -> Result<(), BlobStoreError> {
                match &self.native {
                    Some(native) => native.delete(&self.inner.path(key)?, version).await,
                    None => self.inner.delete(key, version).await,
                }
            }
        }
    };
}

delegate_cloud_blob_store!(S3BlobStore);
delegate_cloud_blob_store!(GcsBlobStore);

async fn preflight_exact_operations(
    store: &dyn BlobStore,
    provider: &str,
    target: &str,
    correction: &str,
) -> Result<(), BlobStoreError> {
    let key = ObjectKey::new(format!(
        ".attune-preflight/{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ))?;
    let bytes = Bytes::from_static(b"attune storage preflight");
    let stored = store
        .put(&key, body_from_bytes(bytes.clone()), sha256(&bytes))
        .await
        .map_err(|_| {
            preflight_error(
                provider,
                target,
                "could not create a versioned object",
                correction,
            )
        })?;

    let read_result = async {
        let read = store.get(&key, &stored.provider_version, None).await?;
        let chunks = read.try_collect::<Vec<_>>().await?;
        if chunks.concat() != bytes {
            return Err(BlobStoreError::Backend(
                "preflight object contents differed".into(),
            ));
        }
        Ok(())
    }
    .await;
    if read_result.is_err() {
        let _ = store.delete(&key, &stored.provider_version).await;
        return Err(preflight_error(
            provider,
            target,
            "could not read the exact object version returned by the provider",
            correction,
        ));
    }

    store
        .delete(&key, &stored.provider_version)
        .await
        .map_err(|_| {
            preflight_error(
                provider,
                target,
                "could not delete the exact object version returned by the provider",
                correction,
            )
        })?;
    match store.head(&key).await {
        Ok(None) => Ok(()),
        _ => Err(preflight_error(
            provider,
            target,
            "the exact-version delete did not remove the preflight object",
            correction,
        )),
    }
}

fn preflight_error(
    provider: &str,
    target: &str,
    capability: &str,
    correction: &str,
) -> BlobStoreError {
    BlobStoreError::Backend(format!(
        "{provider} storage preflight failed for bucket or path '{target}': {capability}; {correction}"
    ))
}

impl S3NativeDelete {
    async fn put_file_stream(
        &self,
        path: &Path,
        body: BlobBody,
        size: u64,
        digest: [u8; 32],
    ) -> Result<(), BlobStoreError> {
        let authorization = self
            .authorize_direct_upload(
                path,
                &DirectUploadSpec {
                    content_length: size,
                    sha256: digest,
                    content_type: "application/octet-stream".into(),
                    expires_in: Duration::from_secs(60),
                },
            )
            .await?;
        // The signed checksum, content length and If-None-Match are all bound to
        // this one native request. The URL never leaves the API/native adapter.
        let mut request = self.client.put(&authorization.url);
        for (name, value) in authorization.required_headers {
            request = request.header(name, value);
        }
        let response = request
            .body(reqwest::Body::wrap_stream(verify_reader(
                body,
                size,
                Some(digest),
            )))
            .send()
            .await
            .map_err(|_| {
                BlobStoreError::Backend(
                    "S3 atomic file PUT request did not settle successfully".into(),
                )
            })?;
        map_atomic_create_status(response.status())
    }
    async fn authorize_direct_upload(
        &self,
        path: &Path,
        spec: &DirectUploadSpec,
    ) -> Result<DirectUploadAuthorization, BlobStoreError> {
        use object_store::signer::Signer;

        if spec.expires_in.as_secs() == 0 || spec.expires_in > Duration::from_secs(7 * 24 * 60 * 60)
        {
            return Err(BlobStoreError::Backend(
                "S3 direct upload expiration must be between 1 second and 7 days".into(),
            ));
        }
        let mut url = self
            .store
            .signed_url(reqwest::Method::PUT, path, spec.expires_in)
            .await
            .map_err(map_backend_error)?;
        url.set_query(None);
        let credential = self
            .store
            .credentials()
            .get_credential()
            .await
            .map_err(map_backend_error)?;
        presign_s3_put(
            url,
            &credential,
            &self.region,
            self.kms_key.as_deref(),
            spec,
            chrono::Utc::now(),
        )
    }

    async fn check_bucket_versioning(&self) -> Result<(), BlobStoreError> {
        use object_store::signer::Signer;

        let mut url = self
            .store
            .signed_url(
                reqwest::Method::GET,
                &Path::from(""),
                std::time::Duration::from_secs(60),
            )
            .await
            .map_err(|_| s3_versioning_access_error(&self.bucket))?;
        url.set_query(None);
        url.query_pairs_mut().append_key_only("versioning");

        let credential = self
            .store
            .credentials()
            .get_credential()
            .await
            .map_err(|_| s3_versioning_access_error(&self.bucket))?;
        let mut signed =
            object_store::client::HttpRequest::new(object_store::client::HttpRequestBody::empty());
        *signed.method_mut() = reqwest::Method::GET;
        *signed.uri_mut() = url
            .as_str()
            .parse()
            .map_err(|_| s3_versioning_access_error(&self.bucket))?;
        AwsAuthorizer::new(&credential, "s3", &self.region)
            .try_authorize(&mut signed, None)
            .map_err(|_| s3_versioning_access_error(&self.bucket))?;
        let response = self
            .client
            .get(url)
            .headers(signed.headers().clone())
            .send()
            .await
            .map_err(|_| s3_versioning_access_error(&self.bucket))?;
        if !response.status().is_success() {
            return Err(s3_versioning_access_error(&self.bucket));
        }
        let body = response
            .text()
            .await
            .map_err(|_| s3_versioning_access_error(&self.bucket))?;
        let status = body
            .split_once("<Status>")
            .and_then(|(_, rest)| rest.split_once("</Status>"))
            .map(|(status, _)| status.trim());
        if status == Some("Enabled") {
            return Ok(());
        }
        let state = if status == Some("Suspended") {
            "suspended"
        } else {
            "disabled"
        };
        Err(preflight_error(
            "S3",
            &self.bucket,
            &format!("bucket versioning is {state}"),
            "enable S3 bucket versioning before starting Attune",
        ))
    }

    async fn delete(
        &self,
        path: &Path,
        provider_version: &ProviderVersion,
    ) -> Result<(), BlobStoreError> {
        use object_store::signer::Signer;

        let version_id = provider_version.version_id()?;
        let mut url = self
            .store
            .signed_url(
                reqwest::Method::DELETE,
                path,
                std::time::Duration::from_secs(60),
            )
            .await
            .map_err(map_backend_error)?;
        url.set_query(None);
        url.query_pairs_mut().append_pair("versionId", version_id);

        let credential = self
            .store
            .credentials()
            .get_credential()
            .await
            .map_err(map_backend_error)?;
        let mut signed =
            object_store::client::HttpRequest::new(object_store::client::HttpRequestBody::empty());
        *signed.method_mut() = reqwest::Method::DELETE;
        let uri: reqwest::Url = url.clone();
        *signed.uri_mut() = uri
            .as_str()
            .parse()
            .map_err(|error| BlobStoreError::Backend(format!("invalid S3 URL: {error}")))?;
        AwsAuthorizer::new(&credential, "s3", &self.region)
            .try_authorize(&mut signed, None)
            .map_err(map_backend_error)?;
        let response = self
            .client
            .delete(url)
            .headers(signed.headers().clone())
            .send()
            .await
            .map_err(|error| BlobStoreError::Backend(error.to_string()))?;
        map_exact_delete_status(response.status())
    }
}

fn presign_s3_put(
    mut url: reqwest::Url,
    credential: &AwsCredential,
    region: &str,
    kms_key: Option<&str>,
    spec: &DirectUploadSpec,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<DirectUploadAuthorization, BlobStoreError> {
    const ALGORITHM: &str = "AWS4-HMAC-SHA256";
    const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

    let digest_hex = encode_digest(&spec.sha256);
    let digest_base64 = base64::engine::general_purpose::STANDARD.encode(spec.sha256);
    let mut required_headers = BTreeMap::from([
        (
            "content-length".to_string(),
            spec.content_length.to_string(),
        ),
        ("content-type".to_string(), spec.content_type.clone()),
        ("if-none-match".to_string(), "*".to_string()),
        ("x-amz-checksum-sha256".to_string(), digest_base64),
        ("x-amz-meta-attune-sha256".to_string(), digest_hex),
    ]);
    if let Some(kms_key) = kms_key {
        required_headers.insert(
            "x-amz-server-side-encryption".to_string(),
            "aws:kms".to_string(),
        );
        required_headers.insert(
            "x-amz-server-side-encryption-aws-kms-key-id".to_string(),
            kms_key.to_string(),
        );
    }
    for (name, value) in &required_headers {
        reqwest::header::HeaderValue::from_str(value).map_err(|error| {
            BlobStoreError::Backend(format!("invalid S3 direct upload header {name}: {error}"))
        })?;
    }

    let host = url[url::Position::BeforeHost..url::Position::AfterPort].to_string();
    if host.is_empty() {
        return Err(BlobStoreError::Backend(
            "S3 direct upload URL has no host".into(),
        ));
    }
    let mut signed_header_values = required_headers.clone();
    signed_header_values.insert("host".to_string(), host);
    let signed_headers = signed_header_values
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(";");
    let canonical_headers = signed_header_values
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", normalize_header_value(value)))
        .collect::<String>();

    let short_date = now.format("%Y%m%d").to_string();
    let timestamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let scope = format!("{short_date}/{region}/s3/aws4_request");
    let mut query = BTreeMap::from([
        ("X-Amz-Algorithm".to_string(), ALGORITHM.to_string()),
        (
            "X-Amz-Credential".to_string(),
            format!("{}/{}", credential.key_id, scope),
        ),
        ("X-Amz-Date".to_string(), timestamp.clone()),
        (
            "X-Amz-Expires".to_string(),
            spec.expires_in.as_secs().to_string(),
        ),
        ("X-Amz-SignedHeaders".to_string(), signed_headers.clone()),
    ]);
    if let Some(token) = &credential.token {
        query.insert("X-Amz-Security-Token".to_string(), token.clone());
    }
    let canonical_query = query
        .iter()
        .map(|(key, value)| format!("{}={}", aws_percent_encode(key), aws_percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let canonical_request = format!(
        "PUT\n{}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{UNSIGNED_PAYLOAD}",
        url.path()
    );
    let canonical_request_hash = encode_digest(&Sha256::digest(canonical_request).into());
    let string_to_sign = format!("{ALGORITHM}\n{timestamp}\n{scope}\n{canonical_request_hash}");
    let date_key = hmac_sha256(
        format!("AWS4{}", credential.secret_key).as_bytes(),
        short_date.as_bytes(),
    );
    let region_key = hmac_sha256(&date_key, region.as_bytes());
    let service_key = hmac_sha256(&region_key, b"s3");
    let signing_key = hmac_sha256(&service_key, b"aws4_request");
    let signature = encode_digest(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
    url.set_query(Some(&format!(
        "{canonical_query}&X-Amz-Signature={signature}"
    )));

    Ok(DirectUploadAuthorization {
        url: url.into(),
        required_headers,
    })
}

fn normalize_header_value(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn aws_percent_encode(value: &str) -> String {
    use std::fmt::Write;

    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    encoded
}

fn hmac_sha256(key: &[u8], value: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC-SHA256 accepts any key length");
    mac.update(value);
    mac.finalize().into_bytes().into()
}

fn s3_versioning_access_error(bucket: &str) -> BlobStoreError {
    preflight_error(
        "S3",
        bucket,
        "bucket versioning could not be inspected",
        "grant the API identity s3:GetBucketVersioning and check bucket connectivity",
    )
}

impl GcsNativeDelete {
    async fn put_file_stream(
        &self,
        path: &Path,
        body: BlobBody,
        size: u64,
        digest: [u8; 32],
    ) -> Result<(), BlobStoreError> {
        let mut url = reqwest::Url::parse(&self.base_url)
            .map_err(|_| BlobStoreError::Backend("Invalid GCS native endpoint".into()))?;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| BlobStoreError::Backend("GCS endpoint cannot be a base".into()))?;
            segments.pop_if_empty().push(&self.bucket);
            for segment in path.as_ref().split('/') {
                segments.push(segment);
            }
        }
        let credential = self
            .store
            .credentials()
            .get_credential()
            .await
            .map_err(map_backend_error)?;
        let response = self
            .client
            .put(url)
            .bearer_auth(&credential.bearer)
            .header("x-goog-if-generation-match", "0")
            .header(reqwest::header::CONTENT_LENGTH, size)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(reqwest::Body::wrap_stream(verify_reader(
                body,
                size,
                Some(digest),
            )))
            .send()
            .await
            .map_err(|_| {
                BlobStoreError::Backend(
                    "GCS atomic file PUT request did not settle successfully".into(),
                )
            })?;
        // GCS head verification independently hashes the actual stored bytes.
        map_atomic_create_status(response.status())
    }
    async fn delete(
        &self,
        path: &Path,
        provider_version: &ProviderVersion,
    ) -> Result<(), BlobStoreError> {
        let generation = provider_version.version_id()?;
        let mut url = reqwest::Url::parse(&self.base_url)
            .map_err(|error| BlobStoreError::Backend(error.to_string()))?;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| BlobStoreError::Backend("GCS base URL cannot be a base".into()))?;
            segments.pop_if_empty().push(&self.bucket);
            for segment in path.as_ref().split('/') {
                segments.push(segment);
            }
        }
        let credential = self
            .store
            .credentials()
            .get_credential()
            .await
            .map_err(map_backend_error)?;
        let response = self
            .client
            .delete(url)
            .bearer_auth(&credential.bearer)
            .header("x-goog-if-generation-match", generation)
            .send()
            .await
            .map_err(|error| BlobStoreError::Backend(error.to_string()))?;
        map_exact_delete_status(response.status())
    }
}

fn map_exact_delete_status(status: reqwest::StatusCode) -> Result<(), BlobStoreError> {
    match status {
        status if status.is_success() || status == reqwest::StatusCode::NOT_FOUND => Ok(()),
        reqwest::StatusCode::PRECONDITION_FAILED | reqwest::StatusCode::CONFLICT => {
            Err(BlobStoreError::VersionMismatch)
        }
        status => Err(BlobStoreError::Backend(format!(
            "exact object deletion returned HTTP {status}"
        ))),
    }
}

fn map_atomic_create_status(status: reqwest::StatusCode) -> Result<(), BlobStoreError> {
    match status {
        status if status.is_success() => Ok(()),
        reqwest::StatusCode::CONFLICT | reqwest::StatusCode::PRECONDITION_FAILED => {
            Err(BlobStoreError::Conflict)
        }
        status => Err(BlobStoreError::Backend(format!(
            "atomic file creation returned HTTP {status}"
        ))),
    }
}

fn provider_version(
    meta: &object_store::ObjectMeta,
    require_provider_version: bool,
) -> Option<ProviderVersion> {
    let version = meta
        .version
        .as_ref()
        .and_then(|value| ProviderVersion::from_stored(format!("v:{value}")).ok());
    if require_provider_version {
        version
    } else {
        version.or_else(|| {
            meta.e_tag
                .as_ref()
                .and_then(|value| ProviderVersion::from_stored(format!("e:{value}")).ok())
        })
    }
}

fn map_backend_error(error: object_store::Error) -> BlobStoreError {
    match error {
        object_store::Error::NotFound { .. } => BlobStoreError::NotFound,
        object_store::Error::AlreadyExists { .. } => BlobStoreError::Conflict,
        object_store::Error::Precondition { .. } => BlobStoreError::VersionMismatch,
        error => BlobStoreError::Backend(error.to_string()),
    }
}

pub(crate) fn encode_digest(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn decode_digest(value: &str) -> Result<[u8; 32], BlobStoreError> {
    if value.len() != 64 {
        return Err(BlobStoreError::DigestMismatch);
    }
    let mut digest = [0_u8; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
            .map_err(|_| BlobStoreError::DigestMismatch)?;
    }
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{stream::BoxStream, TryStreamExt};
    use object_store::memory::InMemory;
    use object_store::{
        CopyOptions, GetResult, ListResult, MultipartUpload, PutMultipartOptions, PutOptions,
        PutPayload, PutResult,
    };
    use std::{
        fmt,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug)]
    struct UnknownResultStore(InMemory);

    impl fmt::Display for UnknownResultStore {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("UnknownResultStore")
        }
    }

    #[derive(Debug)]
    struct VersionedStore(Arc<dyn ObjectStore>);

    #[derive(Default)]
    struct UploadStats {
        aborted: AtomicBool,
        in_flight_bytes: AtomicUsize,
        max_in_flight_bytes: AtomicUsize,
        part_sizes: std::sync::Mutex<Vec<usize>>,
        read_ranges: std::sync::Mutex<Vec<Option<object_store::GetRange>>>,
    }

    #[derive(Debug)]
    struct RecordingStore {
        inner: Arc<dyn ObjectStore>,
        stats: Arc<UploadStats>,
    }

    impl fmt::Display for RecordingStore {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("RecordingStore")
        }
    }

    #[derive(Debug)]
    struct RecordingUpload {
        inner: Box<dyn MultipartUpload>,
        stats: Arc<UploadStats>,
    }

    impl fmt::Debug for UploadStats {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("UploadStats")
        }
    }

    #[async_trait]
    impl MultipartUpload for RecordingUpload {
        fn put_part(&mut self, data: PutPayload) -> object_store::UploadPart {
            let size = data.content_length();
            self.stats.part_sizes.lock().unwrap().push(size);
            let in_flight = self.stats.in_flight_bytes.fetch_add(size, Ordering::SeqCst) + size;
            self.stats
                .max_in_flight_bytes
                .fetch_max(in_flight, Ordering::SeqCst);
            let future = self.inner.put_part(data);
            let stats = self.stats.clone();
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                let result = future.await;
                stats.in_flight_bytes.fetch_sub(size, Ordering::SeqCst);
                result
            })
        }

        async fn complete(&mut self) -> object_store::Result<PutResult> {
            self.inner.complete().await
        }

        async fn abort(&mut self) -> object_store::Result<()> {
            self.stats.aborted.store(true, Ordering::SeqCst);
            self.inner.abort().await
        }
    }

    #[async_trait]
    impl ObjectStore for RecordingStore {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            options: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.inner.put_opts(location, payload, options).await
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            options: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            Ok(Box::new(RecordingUpload {
                inner: self.inner.put_multipart_opts(location, options).await?,
                stats: self.stats.clone(),
            }))
        }

        async fn get_opts(
            &self,
            location: &Path,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            self.stats
                .read_ranges
                .lock()
                .unwrap()
                .push(options.range.clone());
            self.inner.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<Path>>,
        ) -> BoxStream<'static, object_store::Result<Path>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> object_store::Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &Path,
            to: &Path,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    async fn capture_request_with_body(
        status: u16,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut buffer = [0_u8; 1024];
                let read = socket.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            String::from_utf8(request).unwrap()
        });
        (format!("http://{address}"), task)
    }

    async fn capture_request(status: u16) -> (String, tokio::task::JoinHandle<String>) {
        capture_request_with_body(status, "").await
    }

    impl fmt::Display for VersionedStore {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("VersionedStore")
        }
    }

    #[async_trait]
    impl ObjectStore for VersionedStore {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            options: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.0.put_opts(location, payload, options).await
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            options: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            self.0.put_multipart_opts(location, options).await
        }

        async fn get_opts(
            &self,
            location: &Path,
            mut options: GetOptions,
        ) -> object_store::Result<GetResult> {
            let requested_version = options.version.take();
            let mut result = self.0.get_opts(location, options).await?;
            let current_version =
                result
                    .meta
                    .e_tag
                    .clone()
                    .ok_or_else(|| object_store::Error::Generic {
                        store: "versioned-test",
                        source: std::io::Error::other("missing test object ETag").into(),
                    })?;
            if requested_version
                .as_deref()
                .is_some_and(|requested| requested != current_version)
            {
                return Err(object_store::Error::Precondition {
                    path: location.to_string(),
                    source: std::io::Error::other("object version changed").into(),
                });
            }
            result.meta.version = Some(current_version);
            Ok(result)
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<Path>>,
        ) -> BoxStream<'static, object_store::Result<Path>> {
            self.0.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
            self.0.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> object_store::Result<ListResult> {
            self.0.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &Path,
            to: &Path,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.0.copy_opts(from, to, options).await
        }
    }

    #[async_trait]
    impl ObjectStore for UnknownResultStore {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            options: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.0.put_opts(location, payload, options).await?;
            Err(object_store::Error::Generic {
                store: "unknown-result",
                source: std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "response was lost",
                )
                .into(),
            })
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            options: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            self.0.put_multipart_opts(location, options).await
        }

        async fn get_opts(
            &self,
            location: &Path,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            self.0.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<Path>>,
        ) -> BoxStream<'static, object_store::Result<Path>> {
            self.0.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
            self.0.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> object_store::Result<ListResult> {
            self.0.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &Path,
            to: &Path,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.0.copy_opts(from, to, options).await
        }
    }

    async fn contract(store: &dyn BlobStore) {
        let key = ObjectKey::new("v1/test/blob").unwrap();
        let bytes = Bytes::from_static(b"immutable bytes");
        let digest = sha256(&bytes);
        let stored = store
            .put(&key, body_from_bytes(bytes.clone()), digest)
            .await
            .unwrap();
        assert_eq!(stored.size, bytes.len() as u64);
        assert_eq!(stored.sha256, digest);
        assert!(matches!(
            store
                .put(&key, body_from_bytes(bytes.clone()), digest)
                .await,
            Err(BlobStoreError::Conflict)
        ));

        let read = store
            .get(&key, &stored.provider_version, None)
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(read.concat(), bytes);
        let range = store
            .get(
                &key,
                &stored.provider_version,
                Some(ByteRange::new(2, 7).unwrap()),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(range.concat(), Bytes::from_static(b"mutab"));

        assert_eq!(store.head(&key).await.unwrap().unwrap(), stored);
        assert_eq!(
            store
                .head_version(&key, &stored.provider_version)
                .await
                .unwrap()
                .unwrap(),
            stored
        );
        let wrong_version = match stored.provider_version.as_stored().split_at(2).0 {
            "v:" => ProviderVersion::from_stored("v:not-the-current-version").unwrap(),
            "e:" => ProviderVersion::from_stored("e:not-the-current-etag").unwrap(),
            _ => unreachable!(),
        };
        assert!(matches!(
            store.head_version(&key, &wrong_version).await,
            Err(BlobStoreError::VersionMismatch)
        ));
        store.delete(&key, &stored.provider_version).await.unwrap();
        store.delete(&key, &stored.provider_version).await.unwrap();
        assert!(store.head(&key).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn filesystem_passes_contract() {
        let directory = tempfile::tempdir().unwrap();
        contract(&FilesystemBlobStore::new(directory.path()).unwrap()).await;
    }

    #[tokio::test]
    async fn filesystem_put_verifies_the_bytes_at_the_observed_version() {
        let directory = tempfile::tempdir().unwrap();
        let store = FilesystemBlobStore::new(directory.path()).unwrap();
        let key = ObjectKey::new("artifact-observation").unwrap();
        let bytes = Bytes::from_static(b"second");
        let observed = store
            .put(&key, body_from_bytes(bytes.clone()), sha256(&bytes))
            .await
            .unwrap();
        let inconsistent = StoredObject {
            sha256: sha256(b"first!"),
            ..observed.clone()
        };
        assert!(matches!(
            store.verify_installed_object(inconsistent).await,
            Err(BlobStoreError::DigestMismatch)
        ));
        assert_eq!(
            store
                .verify_installed_object(observed.clone())
                .await
                .unwrap(),
            observed
        );
    }

    #[tokio::test]
    async fn filesystem_retirement_preserves_a_corrected_observation() {
        let directory = tempfile::tempdir().unwrap();
        let store = FilesystemBlobStore::new(directory.path()).unwrap();
        let key = ObjectKey::new("artifact-repair").unwrap();
        let bytes = Bytes::from_static(b"stale");
        let original = store
            .put(&key, body_from_bytes(bytes.clone()), sha256(&bytes))
            .await
            .unwrap();
        let corrected = b"valid";
        let expected = StoredObject {
            sha256: sha256(corrected),
            ..original.clone()
        };
        let rejected = store
            .verify_staged_object(&key, &original.provider_version)
            .await
            .unwrap()
            .unwrap()
            .reject_if_different(&expected)
            .unwrap();
        let path = directory.path().join(key.as_str());
        assert!(matches!(
            store
                .retire_rejected_staged_object(
                    &rejected,
                    Instant::now() + Duration::from_secs(5),
                    0
                )
                .await,
            Err(BlobStoreError::Interrupted(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), bytes.as_ref());
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        std::fs::write(&path, corrected).unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        assert!(matches!(
            store
                .retire_rejected_staged_object(
                    &rejected,
                    Instant::now() + Duration::from_secs(5),
                    i64::MAX
                )
                .await,
            Err(BlobStoreError::VersionMismatch)
        ));
        assert_eq!(std::fs::read(path).unwrap(), corrected);
    }

    #[tokio::test]
    async fn filesystem_preflight_succeeds_and_removes_its_probe() {
        let directory = tempfile::tempdir().unwrap();
        let store = FilesystemBlobStore::new(directory.path()).unwrap();

        store.preflight().await.unwrap();

        assert!(walkdir::WalkDir::new(directory.path())
            .into_iter()
            .filter_map(Result::ok)
            .all(|entry| !entry.file_type().is_file()));
    }

    #[tokio::test]
    async fn filesystem_put_waiting_for_body_does_not_block_another_key() {
        let directory = tempfile::tempdir().unwrap();
        let store = FilesystemBlobStore::new(directory.path()).unwrap();
        let slow = ObjectKey::new("logs/execution/slow").unwrap();
        let fast = ObjectKey::new("logs/execution/fast").unwrap();
        let bytes = Bytes::from_static(b"segment");
        let (polled, body_polled) = tokio::sync::oneshot::channel();
        let (resume, body_resumed) = tokio::sync::oneshot::channel();
        let body = Box::pin(stream::once({
            let bytes = bytes.clone();
            async move {
                polled.send(()).unwrap();
                body_resumed.await.unwrap();
                Ok(bytes)
            }
        }));
        let (slow_result, fast_result) =
            tokio::join!(store.put(&slow, body, sha256(&bytes)), async {
                let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    body_polled.await.unwrap();
                    store
                        .put(&fast, body_from_bytes(bytes.clone()), sha256(&bytes))
                        .await
                })
                .await;
                resume.send(()).unwrap();
                result
            });
        assert_eq!(slow_result.unwrap().size, bytes.len() as u64);
        assert_eq!(fast_result.unwrap().unwrap().size, bytes.len() as u64);
    }

    #[tokio::test]
    async fn filesystem_put_removes_its_staging_tree() {
        let directory = tempfile::tempdir().unwrap();
        let store = FilesystemBlobStore::new(directory.path()).unwrap();
        let key = ObjectKey::new("logs/execution/segment").unwrap();
        let bytes = Bytes::from_static(b"segment");

        store
            .put(&key, body_from_bytes(bytes.clone()), sha256(&bytes))
            .await
            .unwrap();

        assert!(std::fs::read_dir(directory.path().join(".attune-upload"))
            .unwrap()
            .next()
            .is_none());
    }

    #[tokio::test]
    async fn cancelled_filesystem_put_waiting_for_publication_removes_its_staging_file() {
        let directory = tempfile::tempdir().unwrap();
        let store = FilesystemBlobStore::new(directory.path()).unwrap();
        let key = ObjectKey::new("logs/execution/cancelled").unwrap();
        let bytes = Bytes::from_static(b"segment");
        let staging = directory.path().join(".attune-upload");
        let lock = store.mutation_lock.lock().await;
        let (waiting, ready) = tokio::sync::oneshot::channel();
        let mut waiting = Some(waiting);
        let mut publication_lock = std::pin::pin!(store.mutation_lock.lock());
        let publication = std::future::poll_fn(|cx| {
            let polled = publication_lock.as_mut().poll(cx);
            if polled.is_pending() {
                if let Some(waiting) = waiting.take() {
                    waiting.send(()).unwrap();
                }
            }
            polled
        });
        let mut put = Box::pin(store.inner.put_with_publication_lock(
            &key,
            body_from_bytes(bytes.clone()),
            sha256(&bytes),
            publication,
        ));
        tokio::select! {
            result = &mut put => panic!("PUT resolved while publication was locked: {result:?}"),
            ready = tokio::time::timeout(Duration::from_secs(5), ready) => ready.unwrap().unwrap(),
        }
        assert!(std::fs::read_dir(&staging).unwrap().next().is_some());
        drop(put);
        drop(lock);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while std::fs::read_dir(&staging).unwrap().next().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cancelled upload left an orphaned scratch file");
        assert!(store.head(&key).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn s3_passes_contract() {
        let store = Arc::new(VersionedStore(Arc::new(InMemory::new())));
        contract(&S3BlobStore::with_store(store, "s3")).await;
    }

    #[tokio::test]
    async fn gcs_passes_contract() {
        let store = Arc::new(VersionedStore(Arc::new(InMemory::new())));
        contract(&GcsBlobStore::with_store(store, "gcs")).await;
    }

    #[tokio::test]
    async fn direct_upload_is_unsupported_by_filesystem_and_gcs() {
        let directory = tempfile::tempdir().unwrap();
        let filesystem = FilesystemBlobStore::new(directory.path()).unwrap();
        let gcs = GcsBlobStore::with_store(Arc::new(InMemory::new()), "");
        let key = ObjectKey::new("direct/object").unwrap();
        let spec = DirectUploadSpec {
            content_length: 4,
            sha256: sha256(b"body"),
            content_type: "application/octet-stream".into(),
            expires_in: Duration::from_secs(60),
        };

        assert_eq!(
            filesystem
                .authorize_direct_upload(&key, &spec)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            gcs.authorize_direct_upload(&key, &spec).await.unwrap(),
            None
        );
    }

    #[test]
    fn s3_direct_upload_signature_binds_request_fields() {
        use chrono::TimeZone;

        let credential = AwsCredential {
            key_id: "AKID".into(),
            secret_key: "secret".into(),
            token: Some("token+/=".into()),
        };
        let spec = DirectUploadSpec {
            content_length: 12_345,
            sha256: sha256(b"signed body"),
            content_type: "application/octet-stream".into(),
            expires_in: Duration::from_secs(900),
        };
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 9, 15, 12, 34, 56)
            .unwrap();
        let authorization = presign_s3_put(
            reqwest::Url::parse("https://minio.example:9443/bucket/prefix/a%20b%2Bobject").unwrap(),
            &credential,
            "test-region",
            None,
            &spec,
            now,
        )
        .unwrap();

        assert_eq!(
            authorization.required_headers,
            BTreeMap::from([
                ("content-length".into(), "12345".into()),
                ("content-type".into(), "application/octet-stream".into()),
                ("if-none-match".into(), "*".into()),
                (
                    "x-amz-checksum-sha256".into(),
                    base64::engine::general_purpose::STANDARD.encode(spec.sha256),
                ),
                (
                    "x-amz-meta-attune-sha256".into(),
                    encode_digest(&spec.sha256),
                ),
            ])
        );
        let url = reqwest::Url::parse(&authorization.url).unwrap();
        assert_eq!(url.path(), "/bucket/prefix/a%20b%2Bobject");
        let query = url.query_pairs().collect::<BTreeMap<_, _>>();
        assert_eq!(query["X-Amz-Algorithm"], "AWS4-HMAC-SHA256");
        assert_eq!(
            query["X-Amz-Credential"],
            "AKID/20260915/test-region/s3/aws4_request"
        );
        assert_eq!(query["X-Amz-Date"], "20260915T123456Z");
        assert_eq!(query["X-Amz-Expires"], "900");
        assert_eq!(query["X-Amz-Security-Token"], "token+/=");
        assert_eq!(
            query["X-Amz-SignedHeaders"],
            "content-length;content-type;host;if-none-match;x-amz-checksum-sha256;x-amz-meta-attune-sha256"
        );
        assert_eq!(
            query["X-Amz-Signature"],
            "15dbc1d101cfeef2356894d1d3a8fad86b36ccd836ebb7c1dce3166be04d7d79"
        );
        let raw_query = url.query().unwrap();
        assert!(raw_query.contains("X-Amz-Security-Token=token%2B%2F%3D"));
        assert!(raw_query.contains("X-Amz-SignedHeaders=content-length%3Bcontent-type%3Bhost"));
        assert_eq!(
            authorization,
            presign_s3_put(
                reqwest::Url::parse("https://minio.example:9443/bucket/prefix/a%20b%2Bobject",)
                    .unwrap(),
                &credential,
                "test-region",
                None,
                &spec,
                now,
            )
            .unwrap()
        );
    }

    #[test]
    fn s3_direct_upload_signature_binds_kms_headers() {
        use chrono::TimeZone;

        let credential = AwsCredential {
            key_id: "AKID".into(),
            secret_key: "secret".into(),
            token: None,
        };
        let spec = DirectUploadSpec {
            content_length: 4,
            sha256: sha256(b"body"),
            content_type: "application/octet-stream".into(),
            expires_in: Duration::from_secs(60),
        };
        let authorization = presign_s3_put(
            reqwest::Url::parse("https://s3.example/bucket/object").unwrap(),
            &credential,
            "test-region",
            Some("arn:aws:kms:test-region:123456789012:key/key-id"),
            &spec,
            chrono::Utc
                .with_ymd_and_hms(2026, 9, 15, 12, 34, 56)
                .unwrap(),
        )
        .unwrap();

        assert_eq!(
            authorization.required_headers["x-amz-server-side-encryption"],
            "aws:kms"
        );
        assert_eq!(
            authorization.required_headers["x-amz-server-side-encryption-aws-kms-key-id"],
            "arn:aws:kms:test-region:123456789012:key/key-id"
        );
        let url = reqwest::Url::parse(&authorization.url).unwrap();
        let signed_headers = url
            .query_pairs()
            .find_map(|(name, value)| (name == "X-Amz-SignedHeaders").then_some(value))
            .unwrap();
        assert!(signed_headers.contains("x-amz-server-side-encryption"));
        assert!(signed_headers.contains("x-amz-server-side-encryption-aws-kms-key-id"));
    }

    #[tokio::test]
    async fn s3_direct_upload_targets_the_prefixed_exact_key() {
        let native_store = object_store::aws::AmazonS3Builder::new()
            .with_bucket_name("bucket")
            .with_region("test-region")
            .with_endpoint("http://127.0.0.1:9000")
            .with_allow_http(true)
            .with_access_key_id("access")
            .with_secret_access_key("secret")
            .build()
            .unwrap();
        let store = S3BlobStore {
            inner: ObjectStoreBlobStore::new(
                Arc::new(native_store.clone()),
                "configured/prefix",
                true,
                true,
            ),
            native: Some(S3NativeDelete {
                store: native_store,
                bucket: "bucket".into(),
                region: "test-region".into(),
                kms_key: None,
                client: reqwest::Client::new(),
            }),
        };
        let key = ObjectKey::new("folder/a b+object").unwrap();
        let spec = DirectUploadSpec {
            content_length: 4,
            sha256: sha256(b"body"),
            content_type: "text/plain".into(),
            expires_in: Duration::from_secs(60),
        };

        let authorization = store
            .authorize_direct_upload(&key, &spec)
            .await
            .unwrap()
            .unwrap();
        let url = reqwest::Url::parse(&authorization.url).unwrap();
        assert_eq!(
            url.path(),
            "/bucket/configured/prefix/folder/a%20b%2Bobject"
        );
    }

    #[tokio::test]
    #[ignore = "integration test - requires versioned S3 storage"]
    async fn s3_direct_upload_authorization_puts_and_verifies_exact_bytes() {
        let endpoint = std::env::var("ATTUNE_TEST_S3_ENDPOINT").unwrap();
        let bucket = std::env::var("ATTUNE_TEST_S3_BUCKET").unwrap();
        let region = std::env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".to_string());
        let prefix = format!(
            "{}/direct-upload-{}",
            std::env::var("ATTUNE_TEST_S3_PREFIX").unwrap(),
            uuid::Uuid::new_v4().simple()
        );
        let store = S3BlobStore::new(&bucket, &region, &prefix, Some(&endpoint), None).unwrap();
        let key = ObjectKey::new("artifact/body").unwrap();
        let content = Bytes::from_static(b"direct upload through S3");
        let digest = sha256(&content);
        let authorization = store
            .authorize_direct_upload(
                &key,
                &DirectUploadSpec {
                    content_length: content.len() as u64,
                    sha256: digest,
                    content_type: "application/octet-stream".to_string(),
                    expires_in: Duration::from_secs(60),
                },
            )
            .await
            .unwrap()
            .unwrap();
        let client = reqwest::Client::new();
        let mut request = client.put(&authorization.url);
        for (name, value) in &authorization.required_headers {
            request = request.header(name, value);
        }
        let response = request.body(content.clone()).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let version = response
            .headers()
            .get("x-amz-version-id")
            .unwrap()
            .to_str()
            .unwrap();
        let version = ProviderVersion::from_stored(format!("v:{version}")).unwrap();
        let stored = store.head_version(&key, &version).await.unwrap().unwrap();
        assert_eq!(stored.size, content.len() as u64);
        assert_eq!(stored.sha256, digest);

        let mut retry = client.put(&authorization.url);
        for (name, value) in &authorization.required_headers {
            retry = retry.header(name, value);
        }
        assert_eq!(
            retry.body(content).send().await.unwrap().status(),
            reqwest::StatusCode::PRECONDITION_FAILED
        );
        store.delete(&key, &version).await.unwrap();
    }

    #[tokio::test]
    async fn ranged_get_reaches_the_provider_without_fetching_the_full_object() {
        let stats = Arc::new(UploadStats::default());
        let recording = Arc::new(RecordingStore {
            inner: Arc::new(InMemory::new()),
            stats: stats.clone(),
        });
        let store = S3BlobStore::with_store(Arc::new(VersionedStore(recording)), "");
        let key = ObjectKey::new("recorded-range").unwrap();
        let bytes = Bytes::from_static(b"0123456789");
        let stored = store
            .put(&key, body_from_bytes(bytes.clone()), sha256(&bytes))
            .await
            .unwrap();
        stats.read_ranges.lock().unwrap().clear();

        let read = store
            .get(
                &key,
                &stored.provider_version,
                Some(ByteRange::new(3, 5).unwrap()),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .concat();

        assert_eq!(read, Bytes::from_static(b"34"));
        assert_eq!(
            *stats.read_ranges.lock().unwrap(),
            vec![None, Some(object_store::GetRange::Bounded(3..5))]
        );
    }

    #[tokio::test]
    async fn pinned_get_halves_provider_requests_for_a_ten_mib_object() {
        let stats = Arc::new(UploadStats::default());
        let recording = Arc::new(RecordingStore {
            inner: Arc::new(InMemory::new()),
            stats: stats.clone(),
        });
        let store = S3BlobStore::with_store(Arc::new(VersionedStore(recording)), "");
        let key = ObjectKey::new("ten-mib-log-segment").unwrap();
        let bytes = Bytes::from(vec![b'x'; 10 * 1024 * 1024]);
        let digest = sha256(&bytes);
        let stored = store
            .put(&key, body_from_bytes(bytes.clone()), digest)
            .await
            .unwrap();
        stats.read_ranges.lock().unwrap().clear();

        let legacy_read = store
            .get(&key, &stored.provider_version, None)
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .concat();
        assert_eq!(legacy_read, bytes);
        assert_eq!(*stats.read_ranges.lock().unwrap(), vec![None, None]);
        stats.read_ranges.lock().unwrap().clear();

        let read = store
            .get_pinned(
                &key,
                &stored.provider_version,
                stored.size,
                stored.sha256,
                None,
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .concat();

        assert_eq!(read, bytes);
        assert_eq!(*stats.read_ranges.lock().unwrap(), vec![None]);
    }

    #[tokio::test]
    async fn pinned_get_validates_recorded_length_and_digest() {
        let store =
            S3BlobStore::with_store(Arc::new(VersionedStore(Arc::new(InMemory::new()))), "");
        let key = ObjectKey::new("pinned-validation").unwrap();
        let bytes = Bytes::from_static(b"validated bytes");
        let stored = store
            .put(&key, body_from_bytes(bytes.clone()), sha256(&bytes))
            .await
            .unwrap();

        assert!(matches!(
            store
                .get_pinned(
                    &key,
                    &stored.provider_version,
                    stored.size + 1,
                    stored.sha256,
                    None,
                )
                .await,
            Err(BlobStoreError::Interrupted(_))
        ));
        let result = store
            .get_pinned(&key, &stored.provider_version, stored.size, [0; 32], None)
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await;
        assert!(matches!(result, Err(BlobStoreError::DigestMismatch)));
    }

    #[tokio::test]
    async fn cloud_adapters_reject_objects_without_provider_versions() {
        for store in [
            &S3BlobStore::with_store(Arc::new(InMemory::new()), "s3") as &dyn BlobStore,
            &GcsBlobStore::with_store(Arc::new(InMemory::new()), "gcs") as &dyn BlobStore,
        ] {
            let key = ObjectKey::new("unversioned").unwrap();
            let bytes = Bytes::from_static(b"bytes");
            assert!(matches!(
                store
                    .put(&key, body_from_bytes(bytes.clone()), sha256(&bytes))
                    .await,
                Err(BlobStoreError::Backend(message)) if message.contains("object version")
            ));
        }
    }

    #[test]
    fn provider_versions_reject_null_and_blank_values() {
        for version in ["v:", "v: ", "v:null", "e:", "e:  "] {
            assert!(matches!(
                ProviderVersion::from_stored(version),
                Err(BlobStoreError::InvalidVersion)
            ));
        }
    }

    #[tokio::test]
    async fn gcs_preflight_accepts_generation_aware_operations() {
        let store = GcsBlobStore::with_store(
            Arc::new(VersionedStore(Arc::new(InMemory::new()))),
            "gcs-preflight",
        );

        store.preflight().await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_and_digest_mismatched_writes_publish_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let store = FilesystemBlobStore::new(directory.path()).unwrap();
        let key = ObjectKey::new("interrupted").unwrap();
        let interrupted = stream::iter([
            Ok(Bytes::from_static(b"partial")),
            Err(BlobStoreError::Backend("connection lost".into())),
        ])
        .boxed();
        assert!(matches!(
            store.put(&key, interrupted, sha256(b"partial")).await,
            Err(BlobStoreError::Interrupted(_))
        ));
        assert!(store.head(&key).await.unwrap().is_none());

        assert!(matches!(
            store
                .put(&key, body_from_bytes(Bytes::from_static(b"body")), [0; 32])
                .await,
            Err(BlobStoreError::DigestMismatch)
        ));
        assert!(store.head(&key).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn unknown_successful_write_is_reconciled() {
        let store = S3BlobStore::with_store(
            Arc::new(VersionedStore(Arc::new(
                UnknownResultStore(InMemory::new()),
            ))),
            "unknown",
        );
        let key = ObjectKey::new("result").unwrap();
        let bytes = Bytes::from_static(b"committed before connection loss");
        let stored = store
            .put(&key, body_from_bytes(bytes.clone()), sha256(&bytes))
            .await
            .unwrap();

        assert_eq!(stored.sha256, sha256(&bytes));
        assert_eq!(stored.size, bytes.len() as u64);
    }

    #[tokio::test]
    async fn exact_version_and_stored_digest_detect_tampering() {
        let inner = Arc::new(InMemory::new());
        let store = S3BlobStore::with_store(Arc::new(VersionedStore(inner.clone())), "");
        let key = ObjectKey::new("tampered").unwrap();
        let original = Bytes::from_static(b"original");
        let stored = store
            .put(&key, body_from_bytes(original.clone()), sha256(&original))
            .await
            .unwrap();

        let mut attributes = Attributes::new();
        attributes.insert(
            Attribute::Metadata(Cow::Borrowed(DIGEST_METADATA_KEY)),
            encode_digest(&sha256(&original)).into(),
        );
        inner
            .put_opts(
                &Path::from("tampered"),
                Bytes::from_static(b"changed!").into(),
                PutOptions::from(attributes),
            )
            .await
            .unwrap();
        assert!(matches!(
            store.get(&key, &stored.provider_version, None).await,
            Err(BlobStoreError::VersionMismatch)
        ));

        let current = store.head(&key).await.unwrap().unwrap();
        let result = store
            .get(&key, &current.provider_version, None)
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await;
        assert!(matches!(result, Err(BlobStoreError::DigestMismatch)));
    }

    #[tokio::test]
    async fn deletion_refuses_a_different_provider_version() {
        let store =
            S3BlobStore::with_store(Arc::new(VersionedStore(Arc::new(InMemory::new()))), "");
        let key = ObjectKey::new("exact-delete").unwrap();
        let bytes = Bytes::from_static(b"body");
        let stored = store
            .put(&key, body_from_bytes(bytes.clone()), sha256(&bytes))
            .await
            .unwrap();
        let wrong = ProviderVersion::from_stored("v:not-the-recorded-version").unwrap();

        assert!(matches!(
            store.delete(&key, &wrong).await,
            Err(BlobStoreError::VersionMismatch)
        ));
        assert!(store.head(&key).await.unwrap().is_some());
        store.delete(&key, &stored.provider_version).await.unwrap();
        store.delete(&key, &stored.provider_version).await.unwrap();
    }

    #[tokio::test]
    async fn multipart_upload_is_backpressured_and_aborted_on_interruption() {
        let stats = Arc::new(UploadStats::default());
        let recording = Arc::new(RecordingStore {
            inner: Arc::new(InMemory::new()),
            stats: stats.clone(),
        });
        let store = ObjectStoreBlobStore::new(recording, "", false, false);
        let key = ObjectKey::new("bounded").unwrap();
        let chunk = Bytes::from(vec![7_u8; 1024 * 1024]);
        let body = stream::iter(
            (0..12)
                .map(move |_| Ok(chunk.clone()))
                .chain(std::iter::once(Err(BlobStoreError::Interrupted(
                    "lost".into(),
                )))),
        )
        .boxed();

        assert!(matches!(
            store.put(&key, body, [0; 32]).await,
            Err(BlobStoreError::Interrupted(_))
        ));
        assert!(stats.aborted.load(Ordering::SeqCst));
        assert!(stats
            .part_sizes
            .lock()
            .unwrap()
            .iter()
            .all(|size| *size <= MULTIPART_CHUNK_SIZE));
        assert!(
            stats.max_in_flight_bytes.load(Ordering::SeqCst) <= MULTIPART_CHUNK_SIZE,
            "one upload retains at most one {MULTIPART_CHUNK_SIZE}-byte provider part"
        );
        assert!(store.head(&key).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn mismatched_multipart_upload_is_aborted() {
        let stats = Arc::new(UploadStats::default());
        let store = ObjectStoreBlobStore::new(
            Arc::new(RecordingStore {
                inner: Arc::new(InMemory::new()),
                stats: stats.clone(),
            }),
            "",
            false,
            false,
        );
        let key = ObjectKey::new("digest-mismatch").unwrap();
        let bytes = Bytes::from(vec![3_u8; MULTIPART_CHUNK_SIZE + 1]);

        assert!(matches!(
            store.put(&key, body_from_bytes(bytes), [0; 32]).await,
            Err(BlobStoreError::DigestMismatch)
        ));
        assert!(stats.aborted.load(Ordering::SeqCst));
        assert!(store.head(&key).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn concurrent_upload_provider_memory_scales_by_one_part_each() {
        const TRANSFERS: usize = 4;
        const SOURCE_CHUNKS: usize = 12;
        let stats = Arc::new(UploadStats::default());
        let store = Arc::new(ObjectStoreBlobStore::new(
            Arc::new(RecordingStore {
                inner: Arc::new(InMemory::new()),
                stats: stats.clone(),
            }),
            "",
            true,
            false,
        ));
        let source_chunk = Bytes::from(vec![9_u8; 1024 * 1024]);
        let mut hasher = Sha256::new();
        for _ in 0..SOURCE_CHUNKS {
            hasher.update(&source_chunk);
        }
        let digest = hasher.finalize().into();

        let uploads = (0..TRANSFERS).map(|index| {
            let store = store.clone();
            let source_chunk = source_chunk.clone();
            async move {
                let body = stream::iter(
                    (0..SOURCE_CHUNKS)
                        .map(move |_| Ok(source_chunk.clone()))
                        .collect::<Vec<_>>(),
                )
                .boxed();
                store
                    .put(
                        &ObjectKey::new(format!("concurrent/{index}")).unwrap(),
                        body,
                        digest,
                    )
                    .await
                    .unwrap();
            }
        });
        futures::future::join_all(uploads).await;

        assert!(
            stats.max_in_flight_bytes.load(Ordering::SeqCst) <= TRANSFERS * MULTIPART_CHUNK_SIZE,
            "each concurrent upload retains at most one provider part"
        );
    }

    #[tokio::test]
    async fn verified_reads_are_lazy_and_check_digest_at_eof() {
        let polls = Arc::new(AtomicUsize::new(0));
        let source_polls = polls.clone();
        let source = stream::unfold(0_usize, move |index| {
            let polls = source_polls.clone();
            async move {
                if index == 4 {
                    return None;
                }
                polls.fetch_add(1, Ordering::SeqCst);
                Some((Ok(Bytes::from(vec![index as u8; 64 * 1024])), index + 1))
            }
        })
        .boxed();
        let mut reader = verify_reader(source, 4 * 64 * 1024, Some([0; 32]));

        assert_eq!(polls.load(Ordering::SeqCst), 0);
        for expected_polls in 1..=4 {
            assert_eq!(reader.next().await.unwrap().unwrap().len(), 64 * 1024);
            assert_eq!(polls.load(Ordering::SeqCst), expected_polls);
        }
        assert!(matches!(
            reader.next().await,
            Some(Err(BlobStoreError::DigestMismatch))
        ));
    }

    #[tokio::test]
    async fn filesystem_staged_verification_detects_changed_metadata_before_publication() {
        let directory = tempfile::tempdir().unwrap();
        let store = FilesystemBlobStore::new(directory.path()).unwrap();
        let key = ObjectKey::new("staged/object").unwrap();
        let original = Bytes::from_static(b"original");
        let stored = store
            .put(&key, body_from_bytes(original.clone()), sha256(&original))
            .await
            .unwrap();
        let verified = store
            .verify_staged_object(&key, &stored.provider_version)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(verified.object, stored);
        verified.ensure_unchanged().await.unwrap();
        let path = directory.path().join(key.as_str());
        #[cfg(windows)]
        {
            assert!(std::fs::rename(&path, path.with_extension("replacement")).is_err());
            verified.ensure_unchanged().await.unwrap();
        }
        #[cfg(not(windows))]
        {
            // Use a distinct write time on filesystems with coarse timestamps.
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))
                .unwrap();
            assert!(matches!(
                verified.ensure_unchanged().await,
                Err(BlobStoreError::VersionMismatch)
            ));
        }
    }

    #[tokio::test]
    async fn filesystem_delete_does_not_remove_a_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let store = FilesystemBlobStore::new(directory.path()).unwrap();
        let key = ObjectKey::new("race/object").unwrap();
        let original = Bytes::from_static(b"original");
        let stored = store
            .put(&key, body_from_bytes(original.clone()), sha256(&original))
            .await
            .unwrap();
        let path = directory.path().join(key.as_str());
        tokio::fs::remove_file(&path).await.unwrap();
        tokio::fs::write(&path, b"replacement").await.unwrap();

        assert!(matches!(
            store.delete(&key, &stored.provider_version).await,
            Err(BlobStoreError::VersionMismatch)
        ));
        assert_eq!(tokio::fs::read(path).await.unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn s3_exact_delete_sends_recorded_version_id() {
        let (endpoint, request) = capture_request(204).await;
        let store = object_store::aws::AmazonS3Builder::new()
            .with_bucket_name("bucket")
            .with_region("test-region")
            .with_endpoint(&endpoint)
            .with_allow_http(true)
            .with_access_key_id("access")
            .with_secret_access_key("secret")
            .build()
            .unwrap();
        S3NativeDelete {
            store,
            bucket: "bucket".into(),
            region: "test-region".into(),
            kms_key: None,
            client: reqwest::Client::new(),
        }
        .delete(
            &Path::from("prefix/object"),
            &ProviderVersion::from_stored("v:recorded-version").unwrap(),
        )
        .await
        .unwrap();

        let request = request.await.unwrap().to_ascii_lowercase();
        assert!(request.starts_with("delete /bucket/prefix/object?versionid=recorded-version "));
        assert!(request.contains("\r\nauthorization: aws4-hmac-sha256 "));
    }

    async fn s3_versioning_check(
        status: u16,
        body: &'static str,
    ) -> (Result<(), BlobStoreError>, String) {
        let (endpoint, request) = capture_request_with_body(status, body).await;
        let store = object_store::aws::AmazonS3Builder::new()
            .with_bucket_name("preflight-bucket")
            .with_region("test-region")
            .with_endpoint(&endpoint)
            .with_allow_http(true)
            .with_access_key_id("access")
            .with_secret_access_key("secret")
            .build()
            .unwrap();
        let result = S3NativeDelete {
            store,
            bucket: "preflight-bucket".into(),
            region: "test-region".into(),
            kms_key: None,
            client: reqwest::Client::new(),
        }
        .check_bucket_versioning()
        .await;
        (result, request.await.unwrap())
    }

    #[tokio::test]
    async fn s3_versioning_check_accepts_enabled_bucket() {
        let (result, request) = s3_versioning_check(
            200,
            "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>",
        )
        .await;

        result.unwrap();
        let request = request.to_ascii_lowercase();
        assert!(
            request.starts_with("get /preflight-bucket/?versioning "),
            "unexpected request: {request:?}"
        );
        assert!(request.contains("\r\nauthorization: aws4-hmac-sha256 "));
    }

    #[tokio::test]
    async fn s3_versioning_check_rejects_disabled_and_suspended_buckets() {
        for (body, expected) in [
            ("<VersioningConfiguration/>", "disabled"),
            (
                "<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>",
                "suspended",
            ),
        ] {
            let (result, _) = s3_versioning_check(200, body).await;
            assert!(matches!(
                result,
                Err(BlobStoreError::Backend(message))
                    if message.contains("S3")
                        && message.contains("preflight-bucket")
                        && message.contains(expected)
                        && message.contains("enable S3 bucket versioning")
            ));
        }
    }

    #[tokio::test]
    async fn s3_versioning_check_reports_inaccessible_bucket_without_credentials() {
        let (result, _) = s3_versioning_check(403, "access=secret").await;
        let Err(BlobStoreError::Backend(message)) = result else {
            panic!("expected inaccessible bucket error");
        };
        assert!(message.contains("S3"));
        assert!(message.contains("preflight-bucket"));
        assert!(message.contains("s3:GetBucketVersioning"));
        assert!(!message.contains("access"));
        assert!(!message.contains("secret"));
    }

    #[tokio::test]
    async fn gcs_exact_delete_sends_generation_precondition() {
        let (endpoint, request) = capture_request(204).await;
        let store = object_store::gcp::GoogleCloudStorageBuilder::new()
            .with_bucket_name("bucket")
            .with_base_url(&endpoint)
            .with_bearer_token("token")
            .build()
            .unwrap();
        GcsNativeDelete {
            store,
            bucket: "bucket".into(),
            base_url: endpoint,
            client: reqwest::Client::new(),
        }
        .delete(
            &Path::from("prefix/object"),
            &ProviderVersion::from_stored("v:123456").unwrap(),
        )
        .await
        .unwrap();

        let request = request.await.unwrap().to_ascii_lowercase();
        assert!(request.starts_with("delete /bucket/prefix/object "));
        assert!(request.contains("\r\nx-goog-if-generation-match: 123456\r\n"));
        assert!(request.contains("\r\nauthorization: bearer token\r\n"));
    }

    #[tokio::test]
    async fn native_atomic_file_requests_stream_with_create_only_preconditions() {
        let bytes = Bytes::from_static(b"bounded native file stream");
        let digest = sha256(&bytes);
        let (endpoint, captured) = capture_request(412).await;
        let store = object_store::aws::AmazonS3Builder::new()
            .with_bucket_name("bucket")
            .with_region("test-region")
            .with_endpoint(&endpoint)
            .with_allow_http(true)
            .with_access_key_id("fixture-access")
            .with_secret_access_key("fixture-secret")
            .build()
            .unwrap();
        let native = S3NativeDelete {
            store,
            bucket: "bucket".into(),
            region: "test-region".into(),
            kms_key: None,
            client: reqwest::Client::new(),
        };
        assert!(matches!(
            native
                .put_file_stream(
                    &Path::from("prefix/file"),
                    body_from_bytes(bytes.clone()),
                    bytes.len() as u64,
                    digest
                )
                .await,
            Err(BlobStoreError::Conflict)
        ));
        let request = captured.await.unwrap().to_ascii_lowercase();
        assert!(request.starts_with("put /bucket/prefix/file?"));
        assert!(request.contains("\r\nif-none-match: *\r\n"));
        assert!(request.contains("\r\nx-amz-checksum-sha256:"));
        assert!(request.contains(&format!("\r\ncontent-length: {}\r\n", bytes.len())));

        let (endpoint, captured) = capture_request(412).await;
        let store = object_store::gcp::GoogleCloudStorageBuilder::new()
            .with_bucket_name("bucket")
            .with_base_url(&endpoint)
            .with_bearer_token("fixture-token")
            .build()
            .unwrap();
        let native = GcsNativeDelete {
            store,
            bucket: "bucket".into(),
            base_url: endpoint,
            client: reqwest::Client::new(),
        };
        assert!(matches!(
            native
                .put_file_stream(
                    &Path::from("prefix/file"),
                    body_from_bytes(bytes.clone()),
                    bytes.len() as u64,
                    digest
                )
                .await,
            Err(BlobStoreError::Conflict)
        ));
        let request = captured.await.unwrap().to_ascii_lowercase();
        assert!(request.starts_with("put /bucket/prefix/file "));
        assert!(request.contains("\r\nx-goog-if-generation-match: 0\r\n"));
        assert!(request.contains(&format!("\r\ncontent-length: {}\r\n", bytes.len())));
    }

    #[test]
    fn missing_exact_versions_are_idempotent() {
        assert!(map_exact_delete_status(reqwest::StatusCode::NOT_FOUND).is_ok());
    }
}
