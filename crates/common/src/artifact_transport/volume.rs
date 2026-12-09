//! Volume-based artifact file transport.
//!
//! Reads and writes files directly on a shared filesystem. This is the
//! fast path used when the worker/sensor and API share a mounted volume.

use async_trait::async_trait;
use bytes::Bytes;
use futures::{stream::BoxStream, StreamExt};
#[cfg(unix)]
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
use std::io::Write;
#[cfg(unix)]
use std::io::{Read, Seek};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use tokio::fs;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use super::{
    ensure_checked_parent_dirs, reject_hard_linked_regular_file, resolve_checked_path,
    ApiTransport, ArtifactFileTransport, BoxAsyncReader, ValidatedRelativePath,
};
use crate::auth::WorkerTokenProvider;
use crate::error::{Error, Result};

/// Direct filesystem transport backed by a shared volume directory.
#[derive(Debug, Clone)]
pub struct VolumeTransport {
    base_dir: PathBuf,
    completion_api: Option<ApiTransport>,
}

#[derive(Debug)]
pub struct SealedLogFile {
    _file: std::fs::File,
}
impl SealedLogFile {
    #[cfg(unix)]
    pub fn freeze(&self) -> Result<()> {
        self._file
            .set_permissions(std::fs::Permissions::from_mode(0o444))
            .map_err(|error| Error::Io(format!("Failed to freeze log: {error}")))?;
        self._file
            .sync_all()
            .map_err(|error| Error::Io(format!("Failed to sync log: {error}")))
    }
    #[cfg(not(unix))]
    pub fn freeze(&self) -> Result<()> {
        Err(Error::invalid_state(
            "shared log sealing requires a Unix filesystem",
        ))
    }
}

/// Holds the actual append flock across an asynchronous source-clock check.
pub struct LockedLogAppend {
    file: std::fs::File,
    path: PathBuf,
    size: u64,
}
impl LockedLogAppend {
    pub fn size_bytes(&self) -> u64 {
        self.size
    }
    /// No further task/lock wait between the caller's DB-clock check and bytes.
    /// Recorded encrypted log frames are bounded; legacy appends stay off-thread.
    pub fn append(mut self, content: &[u8]) -> Result<()> {
        self.file.write_all(content).map_err(|error| {
            Error::Io(format!("Failed to append {}: {error}", self.path.display()))
        })?;
        self.file
            .flush()
            .map_err(|error| Error::Io(format!("Failed to flush log: {error}")))?;
        self.file
            .sync_data()
            .map_err(|error| Error::Io(format!("Failed to sync log: {error}")))?;
        Ok(())
    }
}

impl VolumeTransport {
    /// Initialize a shared log without replacing bytes from a concurrent writer.
    pub async fn initialize_log_file(&self, file_path: &str) -> Result<()> {
        let path = self.ensure_parent(file_path).await?;
        tokio::task::spawn_blocking(move || initialize_log_file_blocking(&path))
            .await
            .map_err(|error| Error::Io(format!("Log initialization task failed: {error}")))?
    }

    pub async fn lock_log_append(&self, file_path: &str) -> Result<LockedLogAppend> {
        let path = self.ensure_parent(file_path).await?;
        tokio::task::spawn_blocking(move || lock_log_append_blocking(path))
            .await
            .map_err(|error| Error::Io(format!("Log append lock task failed: {error}")))?
    }
    pub async fn seal_log_file(&self, file_path: &str) -> Result<(SealedLogFile, u64, [u8; 32])> {
        self.seal_log_file_limit(file_path, None, true).await
    }

    pub async fn seal_log_file_bounded(
        &self,
        file_path: &str,
        max_bytes: u64,
    ) -> Result<(SealedLogFile, u64, [u8; 32])> {
        self.seal_log_file_limit(file_path, Some(max_bytes), true)
            .await
    }

    /// Lock/hash without freezing, for the caller's final manifest and source
    /// clock check. Keep the returned flock until publication finishes.
    pub async fn inspect_log_file(
        &self,
        file_path: &str,
        max_bytes: Option<u64>,
    ) -> Result<(SealedLogFile, u64, [u8; 32])> {
        self.seal_log_file_limit(file_path, max_bytes, false).await
    }

    async fn seal_log_file_limit(
        &self,
        file_path: &str,
        max_bytes: Option<u64>,
        freeze: bool,
    ) -> Result<(SealedLogFile, u64, [u8; 32])> {
        let path = self.resolve(file_path).await?;
        tokio::task::spawn_blocking(move || seal_log_file_blocking(path, max_bytes, freeze))
            .await
            .map_err(|error| Error::Io(format!("Log sealing task failed: {error}")))?
    }
}

impl VolumeTransport {
    pub fn new(base_dir: &str) -> Self {
        Self {
            base_dir: PathBuf::from(base_dir),
            completion_api: None,
        }
    }

    pub fn new_with_completion_api(
        base_dir: &str,
        api_url: &str,
        token_provider: std::sync::Arc<WorkerTokenProvider>,
    ) -> Result<Self> {
        Ok(Self {
            base_dir: PathBuf::from(base_dir),
            completion_api: Some(ApiTransport::new_with_worker_token_provider(
                api_url,
                token_provider,
                base_dir,
            )?),
        })
    }

    async fn resolve(&self, file_path: &str) -> Result<PathBuf> {
        let relative = ValidatedRelativePath::new(file_path)?;
        resolve_checked_path(&self.base_dir, &relative).await
    }

    /// Ensure parent directories exist with group-writable permissions.
    async fn ensure_parent(&self, file_path: &str) -> Result<PathBuf> {
        let relative = ValidatedRelativePath::new(file_path)?;
        let path = ensure_checked_parent_dirs(&self.base_dir, &relative).await?;
        if let Some(parent) = path.parent() {
            self.normalize_shared_dir_permissions(parent).await;
        }
        Ok(path)
    }

    #[cfg(unix)]
    async fn normalize_shared_dir_permissions(&self, parent: &Path) {
        use std::os::unix::fs::PermissionsExt;

        let Ok(relative) = parent.strip_prefix(&self.base_dir) else {
            return;
        };

        let mut current = self.base_dir.clone();
        let dirs = std::iter::once(current.clone()).chain(relative.components().map(|component| {
            current.push(component.as_os_str());
            current.clone()
        }));

        for dir in dirs {
            if let Err(e) = fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o2775)).await
            {
                tracing::warn!(
                    "Failed to set shared artifact directory permissions on '{}': {}",
                    dir.display(),
                    e
                );
            }
        }
    }

    #[cfg(not(unix))]
    async fn normalize_shared_dir_permissions(&self, _parent: &Path) {}

    #[cfg(unix)]
    async fn normalize_shared_file_permissions(&self, path: &Path) {
        use std::os::unix::fs::PermissionsExt;

        if let Err(e) = fs::set_permissions(path, std::fs::Permissions::from_mode(0o664)).await {
            tracing::warn!(
                "Failed to set shared artifact file permissions on '{}': {}",
                path.display(),
                e
            );
        }
    }

    #[cfg(not(unix))]
    async fn normalize_shared_file_permissions(&self, _path: &Path) {}

    pub async fn write_stream(
        &self,
        file_path: &str,
        mut content: BoxStream<'static, Result<Bytes>>,
        max_size: u64,
    ) -> Result<u64> {
        let path = self.ensure_parent(file_path).await?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .await
            .map_err(|e| Error::Io(format!("Failed to open {}: {e}", path.display())))?;
        let metadata = file
            .metadata()
            .await
            .map_err(|e| Error::Io(format!("Failed to inspect {}: {e}", path.display())))?;
        reject_hard_linked_regular_file(&path, &metadata)?;
        file.set_len(0)
            .await
            .map_err(|e| Error::Io(format!("Failed to truncate {}: {e}", path.display())))?;

        let mut size = 0_u64;
        while let Some(chunk) = content.next().await {
            let chunk = chunk?;
            size = size
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| Error::Validation("artifact upload size overflow".to_string()))?;
            if size > max_size {
                drop(file);
                let _ = fs::remove_file(&path).await;
                return Err(Error::Validation(format!(
                    "artifact exceeds maximum size of {max_size} bytes"
                )));
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| Error::Io(format!("Failed to write {}: {e}", path.display())))?;
        }
        file.flush()
            .await
            .map_err(|e| Error::Io(format!("Failed to flush {}: {e}", path.display())))?;
        self.normalize_shared_file_permissions(&path).await;
        Ok(size)
    }
}

#[async_trait]
impl ArtifactFileTransport for VolumeTransport {
    async fn write_file(
        &self,
        file_path: &str,
        content: &[u8],
        _content_type: Option<&str>,
    ) -> Result<()> {
        let path = self.ensure_parent(file_path).await?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .await
            .map_err(|e| Error::Io(format!("Failed to open {}: {e}", path.display())))?;
        let metadata = file
            .metadata()
            .await
            .map_err(|e| Error::Io(format!("Failed to inspect {}: {e}", path.display())))?;
        reject_hard_linked_regular_file(&path, &metadata)?;
        file.set_len(0)
            .await
            .map_err(|e| Error::Io(format!("Failed to truncate {}: {e}", path.display())))?;
        file.write_all(content)
            .await
            .map_err(|e| Error::Io(format!("Failed to write {}: {e}", path.display())))?;
        self.normalize_shared_file_permissions(&path).await;
        Ok(())
    }

    async fn write_file_from_path(
        &self,
        file_path: &str,
        source_path: &Path,
        _content_type: Option<&str>,
    ) -> Result<u64> {
        let mut source = fs::File::open(source_path).await.map_err(|error| {
            Error::Io(format!(
                "Failed to open local artifact '{}': {error}",
                source_path.display()
            ))
        })?;
        let path = self.ensure_parent(file_path).await?;
        if source_path == path {
            return source
                .metadata()
                .await
                .map(|metadata| metadata.len())
                .map_err(|error| Error::Io(error.to_string()));
        }
        let mut destination = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .await
            .map_err(|error| Error::Io(format!("Failed to open {}: {error}", path.display())))?;
        let metadata = destination
            .metadata()
            .await
            .map_err(|error| Error::Io(format!("Failed to inspect {}: {error}", path.display())))?;
        reject_hard_linked_regular_file(&path, &metadata)?;
        destination.set_len(0).await.map_err(|error| {
            Error::Io(format!("Failed to truncate {}: {error}", path.display()))
        })?;
        let size = tokio::io::copy(&mut source, &mut destination)
            .await
            .map_err(|error| Error::Io(format!("Failed to copy {}: {error}", path.display())))?;
        destination
            .flush()
            .await
            .map_err(|error| Error::Io(format!("Failed to flush {}: {error}", path.display())))?;
        self.normalize_shared_file_permissions(&path).await;
        Ok(size)
    }

    async fn file_exists(&self, file_path: &str) -> Result<bool> {
        let path = self.resolve(file_path).await?;
        match fs::symlink_metadata(&path).await {
            Ok(metadata) => {
                reject_hard_linked_regular_file(&path, &metadata)?;
                Ok(!metadata.file_type().is_symlink())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::Io(format!(
                "Failed to inspect {}: {e}",
                path.display()
            ))),
        }
    }

    async fn file_size(&self, file_path: &str) -> Result<Option<u64>> {
        let path = self.resolve(file_path).await?;
        match fs::metadata(&path).await {
            Ok(meta) => {
                reject_hard_linked_regular_file(&path, &meta)?;
                Ok(Some(meta.len()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(format!("Failed to stat {}: {e}", path.display()))),
        }
    }

    async fn complete_file(&self, file_path: &str) -> Result<Option<u64>> {
        match &self.completion_api {
            Some(api) => api.complete_file(file_path).await,
            None => self.file_size(file_path).await,
        }
    }

    async fn append_log_file(&self, file_path: &str, content: &[u8]) -> Result<()> {
        if content.is_empty() {
            return Ok(());
        }
        let path = self.ensure_parent(file_path).await?;
        let content = content.to_vec();
        tokio::task::spawn_blocking(move || append_log_file_blocking(path, &content))
            .await
            .map_err(|error| Error::Io(format!("Log append task failed: {error}")))?
    }

    async fn delete_abandoned_log_file(&self, file_path: &str) -> Result<bool> {
        let path = self.resolve(file_path).await?;
        tokio::task::spawn_blocking(move || delete_abandoned_log_file_blocking(path))
            .await
            .map_err(|error| Error::Io(format!("Log cleanup task failed: {error}")))?
    }

    async fn commit_log_segment(
        &self,
        artifact_version: i64,
        sequence: i64,
        content: &[u8],
    ) -> Result<()> {
        self.completion_api
            .as_ref()
            .ok_or_else(|| {
                Error::Configuration("immutable log segments require an API client".to_string())
            })?
            .commit_log_segment(artifact_version, sequence, content)
            .await
    }

    async fn seal_log_stream(&self, artifact_version: i64, truncated: bool) -> Result<()> {
        self.completion_api
            .as_ref()
            .ok_or_else(|| {
                Error::Configuration("immutable log streams require an API client".to_string())
            })?
            .seal_log_stream(artifact_version, truncated)
            .await
    }

    async fn seal_log_stream_with_manifest(
        &self,
        version: i64,
        truncated: bool,
        manifest: &str,
    ) -> Result<()> {
        self.completion_api
            .as_ref()
            .ok_or_else(|| {
                Error::Configuration(
                    "encrypted log streams require an API completion client".into(),
                )
            })?
            .seal_log_stream_with_manifest(version, truncated, manifest)
            .await
    }

    async fn delete_file(&self, file_path: &str) -> Result<()> {
        let path = self.resolve(file_path).await?;
        match fs::symlink_metadata(&path).await {
            Ok(metadata) => reject_hard_linked_regular_file(&path, &metadata)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(Error::Io(format!(
                    "Failed to inspect {}: {e}",
                    path.display()
                )))
            }
        }
        match fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::Io(format!(
                "Failed to delete {}: {e}",
                path.display()
            ))),
        }
    }

    async fn open_reader(&self, file_path: &str, offset: u64) -> Result<BoxAsyncReader> {
        let path = self.resolve(file_path).await?;
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let mut file = options
            .open(&path)
            .await
            .map_err(|e| Error::Io(format!("Failed to open reader for {}: {e}", path.display())))?;
        reject_hard_linked_regular_file(
            &path,
            &file
                .metadata()
                .await
                .map_err(|e| Error::Io(format!("Failed to inspect {}: {e}", path.display())))?,
        )?;
        if offset > 0 {
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| Error::Io(format!("Failed to seek in {}: {e}", path.display())))?;
        }
        Ok(Box::pin(file))
    }

    fn transport_mode(&self) -> &'static str {
        "volume"
    }

    fn base_dir(&self) -> &str {
        self.base_dir.to_str().unwrap_or("/opt/attune/artifacts")
    }

    async fn ensure_parent_dirs(&self, file_path: &str) -> Result<()> {
        self.ensure_parent(file_path).await.map(|_| ())
    }
}

#[cfg(unix)]
fn lock_exclusive(file: &std::fs::File, path: &Path) -> Result<()> {
    // Linux translates flock locks to byte-range locks for NFS mounts. Every
    // shared-log writer and sealer cooperates on the same final file.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if result == 0 {
        Ok(())
    } else {
        Err(Error::Io(format!(
            "Failed to lock {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )))
    }
}

#[cfg(not(unix))]
fn lock_exclusive(_: &std::fs::File, _: &Path) -> Result<()> {
    Err(Error::invalid_state(
        "shared log locking requires a Unix filesystem",
    ))
}

fn initialize_log_file_blocking(path: &Path) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o664);
    match options.open(path) {
        Ok(file) => {
            #[cfg(unix)]
            normalize_log_permissions(&file, path)?;
            drop(file);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            #[cfg(unix)]
            {
                let open = |writable| {
                    OpenOptions::new()
                        .read(true)
                        .write(writable)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                        .open(path)
                };
                match open(true) {
                    Ok(file) => normalize_log_permissions(&file, path)?,
                    Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                        // NFS requires a writable descriptor for LOCK_EX. A
                        // sealed inode needs no permission change or lock.
                        let metadata =
                            open(false)
                                .and_then(|file| file.metadata())
                                .map_err(|error| {
                                    Error::Io(format!(
                                        "Failed to inspect {}: {error}",
                                        path.display()
                                    ))
                                })?;
                        if !metadata.is_file() || metadata.permissions().mode() & 0o222 != 0 {
                            return Err(Error::Io(format!(
                                "Failed to open {} for writing: {error}",
                                path.display()
                            )));
                        }
                        reject_hard_linked_regular_file(path, &metadata)?;
                    }
                    Err(error) => {
                        return Err(Error::Io(format!(
                            "Failed to open {}: {error}",
                            path.display()
                        )))
                    }
                }
            }
            Ok(())
        }
        Err(error) => Err(Error::Io(format!(
            "Failed to initialize {}: {error}",
            path.display()
        ))),
    }
}

#[cfg(unix)]
fn normalize_log_permissions(file: &std::fs::File, path: &Path) -> Result<()> {
    // A retry may have created or sealed the inode first. Recheck it under
    // the same lock as append and seal, and keep sealed files read-only.
    lock_exclusive(file, path)?;
    let metadata = file
        .metadata()
        .map_err(|error| Error::Io(format!("Failed to inspect {}: {error}", path.display())))?;
    if !metadata.is_file() {
        return Err(Error::invalid_state(
            "shared log path is not a regular file",
        ));
    }
    reject_hard_linked_regular_file(path, &metadata)?;
    let mode = metadata.permissions().mode() & 0o777;
    if mode != 0o664 && mode & 0o222 != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(0o664))
            .map_err(|error| {
                Error::Io(format!(
                    "Failed to set permissions on {}: {error}",
                    path.display()
                ))
            })?;
    }
    Ok(())
}

fn append_log_file_blocking(path: PathBuf, content: &[u8]) -> Result<()> {
    lock_log_append_blocking(path)?.append(content)
}

fn lock_log_append_blocking(path: PathBuf) -> Result<LockedLogAppend> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let file = options
        .open(&path)
        .map_err(|error| Error::Io(format!("Failed to open {}: {error}", path.display())))?;
    lock_exclusive(&file, &path)?;
    let metadata = file
        .metadata()
        .map_err(|error| Error::Io(format!("Failed to inspect {}: {error}", path.display())))?;
    reject_hard_linked_regular_file(&path, &metadata)?;
    #[cfg(unix)]
    if metadata.permissions().mode() & 0o222 == 0 {
        return Err(Error::invalid_state("shared log stream is sealed"));
    }
    Ok(LockedLogAppend {
        file,
        path,
        size: metadata.len(),
    })
}

#[cfg(unix)]
fn delete_abandoned_log_file_blocking(path: PathBuf) -> Result<bool> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => {
            return Err(Error::Io(format!(
                "Failed to open {}: {error}",
                path.display()
            )))
        }
    };
    let lock_result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if lock_result != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Ok(false);
        }
        return Err(Error::Io(format!(
            "Failed to lock {} for cleanup: {error}",
            path.display()
        )));
    }
    let opened = file
        .metadata()
        .map_err(|error| Error::Io(format!("Failed to inspect {}: {error}", path.display())))?;
    reject_hard_linked_regular_file(&path, &opened)?;
    let pathname = std::fs::symlink_metadata(&path)
        .map_err(|error| Error::Io(format!("Failed to verify {}: {error}", path.display())))?;
    if pathname.file_type().is_symlink()
        || pathname.dev() != opened.dev()
        || pathname.ino() != opened.ino()
    {
        return Err(Error::invalid_state(
            "shared log path changed while it was being reclaimed",
        ));
    }
    std::fs::remove_file(&path)
        .map_err(|error| Error::Io(format!("Failed to delete {}: {error}", path.display())))?;
    Ok(true)
}

#[cfg(not(unix))]
fn delete_abandoned_log_file_blocking(_: PathBuf) -> Result<bool> {
    Err(Error::invalid_state(
        "shared log cleanup requires a Unix filesystem",
    ))
}

#[cfg(unix)]
fn seal_log_file_blocking(
    path: PathBuf,
    max_bytes: Option<u64>,
    freeze: bool,
) -> Result<(SealedLogFile, u64, [u8; 32])> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut file = options
        .open(&path)
        .map_err(|error| Error::Io(format!("Failed to open {}: {error}", path.display())))?;
    lock_exclusive(&file, &path)?;
    let before = file
        .metadata()
        .map_err(|error| Error::Io(format!("Failed to inspect {}: {error}", path.display())))?;
    reject_hard_linked_regular_file(&path, &before)?;
    if max_bytes.is_some_and(|limit| before.len() > limit) {
        return Err(Error::PermissionDenied(
            "Shared log exceeds its delivery byte cap".into(),
        ));
    }
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|error| Error::Io(format!("Failed to seek {}: {error}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| Error::Io(format!("Failed to read {}: {error}", path.display())))?;
        if read == 0 {
            break;
        }
        total = total
            .checked_add(read as u64)
            .ok_or_else(|| Error::validation("Shared log size overflow"))?;
        if max_bytes.is_some_and(|limit| total > limit) {
            return Err(Error::PermissionDenied(
                "Shared log exceeds its delivery byte cap".into(),
            ));
        }
        hasher.update(&buffer[..read]);
    }
    if freeze {
        file.set_permissions(std::fs::Permissions::from_mode(0o444))
            .map_err(|error| Error::Io(format!("Failed to freeze {}: {error}", path.display())))?;
    }
    file.sync_all()
        .map_err(|error| Error::Io(format!("Failed to sync {}: {error}", path.display())))?;
    let pathname = std::fs::symlink_metadata(&path)
        .map_err(|error| Error::Io(format!("Failed to verify {}: {error}", path.display())))?;
    if pathname.file_type().is_symlink()
        || pathname.dev() != before.dev()
        || pathname.ino() != before.ino()
        || pathname.len() != before.len()
        || pathname.modified().ok() != before.modified().ok()
    {
        return Err(Error::invalid_state(
            "shared log path changed while it was being sealed",
        ));
    }
    Ok((
        SealedLogFile { _file: file },
        before.len(),
        hasher.finalize().into(),
    ))
}

#[cfg(not(unix))]
fn seal_log_file_blocking(
    _: PathBuf,
    _: Option<u64>,
    _: bool,
) -> Result<(SealedLogFile, u64, [u8; 32])> {
    Err(Error::invalid_state(
        "shared log sealing requires a Unix filesystem",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn shared_log_initialization_preserves_existing_bytes() {
        let root = TempDir::new().unwrap();
        let transport = VolumeTransport::new(root.path().to_str().unwrap());
        let path = "shared/stdout.txt";
        transport.initialize_log_file(path).await.unwrap();
        transport
            .write_file(path, b"retained bytes", None)
            .await
            .unwrap();
        transport.initialize_log_file(path).await.unwrap();
        assert_eq!(
            tokio::fs::read(root.path().join(path)).await.unwrap(),
            b"retained bytes"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shared_log_retry_repairs_permissions_without_replacing_bytes() {
        let root = TempDir::new().unwrap();
        let transport = VolumeTransport::new(root.path().to_str().unwrap());
        let relative = "stderr.txt";
        let path = root.path().join(relative);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        file.write_all(b"first writer").unwrap();
        drop(file);

        transport.initialize_log_file(relative).await.unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o664
        );
        assert_eq!(std::fs::read(path).unwrap(), b"first writer");
    }

    #[cfg(unix)]
    #[test]
    fn delayed_log_initialization_does_not_make_a_sealed_file_writable() {
        let root = TempDir::new().unwrap();
        let path = root.path().join("stderr.txt");
        let initializer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o664)
            .open(&path)
            .unwrap();
        append_log_file_blocking(path.clone(), b"sealed bytes").unwrap();
        let (sealed, _, _) = seal_log_file_blocking(path.clone(), None, true).unwrap();
        drop(sealed);

        normalize_log_permissions(&initializer, &path).unwrap();
        drop(initializer);
        initialize_log_file_blocking(&path).unwrap();

        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o444
        );
        assert!(append_log_file_blocking(path.clone(), b"extra").is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"sealed bytes");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn denied_shared_inspection_does_not_freeze_a_valid_prefix() {
        let root = TempDir::new().unwrap();
        let transport = VolumeTransport::new(root.path().to_str().unwrap());
        transport
            .write_file("deferred/log.txt", b"prefix", None)
            .await
            .unwrap();
        let (guard, size, _) = transport
            .inspect_log_file("deferred/log.txt", Some(32))
            .await
            .unwrap();
        assert_eq!(size, 6);
        // Caller denies an expired fence or an incomplete final manifest.
        drop(guard);
        transport
            .append_log_file("deferred/log.txt", b"suffix")
            .await
            .unwrap();
        let (guard, size, _) = transport
            .inspect_log_file("deferred/log.txt", Some(32))
            .await
            .unwrap();
        assert_eq!(size, 12);
        guard.freeze().unwrap();
        drop(guard);
        assert!(transport
            .append_log_file("deferred/log.txt", b"extra")
            .await
            .is_err());
        root.close().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_shared_seal_rejects_oversized_files_before_publication() {
        let root = TempDir::new().unwrap();
        let transport = VolumeTransport::new(root.path().to_str().unwrap());
        transport
            .write_file("bounded/log.txt", b"123456", None)
            .await
            .unwrap();
        assert!(transport
            .seal_log_file_bounded("bounded/log.txt", 5)
            .await
            .is_err());
        transport
            .append_log_file("bounded/log.txt", b"78")
            .await
            .unwrap();
        let (guard, size, _) = transport
            .seal_log_file_bounded("bounded/log.txt", 8)
            .await
            .unwrap();
        assert_eq!(size, 8);
        drop(guard);
        root.close().unwrap();
    }

    async fn read_all(transport: &VolumeTransport, path: &str) -> Result<Vec<u8>> {
        let mut reader = transport.open_reader(path, 0).await?;
        let mut content = Vec::new();
        reader
            .read_to_end(&mut content)
            .await
            .map_err(|error| Error::Io(error.to_string()))?;
        Ok(content)
    }

    #[tokio::test]
    async fn test_write_read_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());

        transport
            .write_file("test/hello.txt", b"Hello, world!", None)
            .await
            .unwrap();
        let content = read_all(&transport, "test/hello.txt").await.unwrap();
        assert_eq!(content, b"Hello, world!");
    }

    #[tokio::test]
    async fn test_overwrite_with_shorter_content_truncates_stale_bytes() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());

        transport
            .write_file("test.txt", b"long content", None)
            .await
            .unwrap();
        transport
            .write_file("test.txt", b"short", None)
            .await
            .unwrap();
        assert_eq!(read_all(&transport, "test.txt").await.unwrap(), b"short");
    }

    #[tokio::test]
    async fn shared_log_appends_without_rewriting_existing_bytes() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());
        transport
            .write_file("logs/v1.txt", b"first", None)
            .await
            .unwrap();

        transport
            .append_log_file("logs/v1.txt", b" second")
            .await
            .unwrap();

        assert_eq!(
            read_all(&transport, "logs/v1.txt").await.unwrap(),
            b"first second"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shared_log_rejects_appends_after_sealing() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());
        transport
            .write_file("logs/v1.txt", b"final", None)
            .await
            .unwrap();

        let (guard, size, digest) = transport.seal_log_file("logs/v1.txt").await.unwrap();
        assert_eq!(size, 5);
        assert_eq!(digest, crate::blob_store::sha256(b"final"));
        drop(guard);
        assert!(transport
            .append_log_file("logs/v1.txt", b"too late")
            .await
            .is_err());
        assert_eq!(read_all(&transport, "logs/v1.txt").await.unwrap(), b"final");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_append_and_seal_produce_one_stable_snapshot() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());
        transport
            .write_file("logs/race.txt", b"base", None)
            .await
            .unwrap();
        let append_transport = transport.clone();
        let seal_transport = transport.clone();

        let append = tokio::spawn(async move {
            append_transport
                .append_log_file("logs/race.txt", b" append")
                .await
        });
        let seal = tokio::spawn(async move { seal_transport.seal_log_file("logs/race.txt").await });
        let (guard, size, digest) = seal.await.unwrap().unwrap();
        let bytes = read_all(&transport, "logs/race.txt").await.unwrap();
        drop(guard);
        let append_result = append.await.unwrap();

        assert_eq!(size, bytes.len() as u64);
        assert_eq!(digest, crate::blob_store::sha256(&bytes));
        if append_result.is_ok() {
            assert_eq!(bytes, b"base append");
        } else {
            assert_eq!(bytes, b"base");
        }
        assert!(transport
            .append_log_file("logs/race.txt", b"later")
            .await
            .is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn abandoned_log_cleanup_skips_a_locked_file() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());
        transport
            .write_file("logs/active.txt", b"active", None)
            .await
            .unwrap();
        let (guard, _, _) = transport.seal_log_file("logs/active.txt").await.unwrap();

        assert!(!transport
            .delete_abandoned_log_file("logs/active.txt")
            .await
            .unwrap());
        assert!(transport.file_exists("logs/active.txt").await.unwrap());
        drop(guard);
        assert!(transport
            .delete_abandoned_log_file("logs/active.txt")
            .await
            .unwrap());
        assert!(!transport.file_exists("logs/active.txt").await.unwrap());
    }

    #[tokio::test]
    async fn streamed_write_enforces_limit_without_collecting_chunks() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());
        let content = futures::stream::iter([
            Ok(Bytes::from_static(b"four")),
            Ok(Bytes::from_static(b"more")),
        ])
        .boxed();

        assert!(matches!(
            transport.write_stream("limited.bin", content, 7).await,
            Err(Error::Validation(_))
        ));
        assert!(!tmp.path().join("limited.bin").exists());
    }

    #[tokio::test]
    async fn test_file_exists() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());

        assert!(!transport.file_exists("nope.txt").await.unwrap());
        transport.write_file("yes.txt", b"ok", None).await.unwrap();
        assert!(transport.file_exists("yes.txt").await.unwrap());
    }

    #[tokio::test]
    async fn test_file_size() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());

        assert_eq!(transport.file_size("nope").await.unwrap(), None);
        transport
            .write_file("f.bin", &[0u8; 42], None)
            .await
            .unwrap();
        assert_eq!(transport.file_size("f.bin").await.unwrap(), Some(42));
    }

    #[tokio::test]
    async fn test_delete_file() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());

        transport.write_file("rm.txt", b"bye", None).await.unwrap();
        transport.delete_file("rm.txt").await.unwrap();
        assert!(!transport.file_exists("rm.txt").await.unwrap());
        // Deleting again is OK
        transport.delete_file("rm.txt").await.unwrap();
    }

    #[tokio::test]
    async fn test_all_operations_reject_unsafe_paths() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());

        assert!(transport
            .write_file("../escape", b"bad", None)
            .await
            .is_err());
        assert!(transport.open_reader("/etc/passwd", 0).await.is_err());
        assert!(transport.file_exists("a/../b").await.is_err());
        assert!(transport.file_size("C:/escape").await.is_err());
        assert!(transport.delete_file("../escape").await.is_err());
        assert!(transport.open_reader("../escape", 0).await.is_err());
        assert!(transport.ensure_parent_dirs("../escape").await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_existing_symlink_component_is_rejected() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        symlink(outside.path(), tmp.path().join("link")).unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());

        assert!(transport
            .write_file("link/escape.txt", b"bad", None)
            .await
            .is_err());
        assert!(!outside.path().join("escape.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_all_file_operations_reject_existing_hard_links() {
        let tmp = TempDir::new().unwrap();
        let transport = VolumeTransport::new(tmp.path().to_str().unwrap());
        let original = tmp.path().join("shared.txt");
        fs::write(&original, b"original").await.unwrap();
        std::fs::hard_link(&original, tmp.path().join("alias.txt")).unwrap();

        assert!(transport
            .write_file("shared.txt", b"bad", None)
            .await
            .is_err());
        assert!(transport.open_reader("shared.txt", 0).await.is_err());
        assert!(transport.file_exists("shared.txt").await.is_err());
        assert!(transport.file_size("shared.txt").await.is_err());
        assert!(transport.delete_file("shared.txt").await.is_err());
        assert!(transport.open_reader("shared.txt", 0).await.is_err());
        assert_eq!(fs::read(&original).await.unwrap(), b"original");
        assert!(tmp.path().join("alias.txt").exists());
    }
}
