//! Filesystem boundaries for legacy runtime setup and launch.

use crate::{Error, Result};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};

pub(crate) fn validate_manifest_name(name: &str) -> Result<&Path> {
    let path = Path::new(name);
    if name.contains(['\\', ':', '\0'])
        || !path
            .components()
            .any(|part| matches!(part, Component::Normal(_)))
        || path.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(Error::validation(
            "Dependency manifest must be a relative pack path",
        ));
    }
    Ok(path)
}

/// Resolve a regular file from a trusted pack root. Missing optional inputs
/// are ordinary, but links and other non-regular inputs are invalid.
pub fn pack_file(root: &Path, relative: &Path) -> Result<Option<PathBuf>> {
    if !relative
        .components()
        .any(|part| matches!(part, Component::Normal(_)))
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(Error::validation(
            "Runtime input must be a relative pack path",
        ));
    }
    let root = absolute_runtime_root(root)?;
    let path = root.join(relative);
    if !checked_path_exists(&root, &path)? {
        return Ok(None);
    }
    if !path
        .symlink_metadata()
        .map_err(|error| Error::io(error.to_string()))?
        .is_file()
    {
        return Err(Error::validation(
            "Runtime input must be a regular pack file",
        ));
    }
    Ok(Some(path))
}

/// Validate a persisted or generated environment path, including a destination
/// that does not exist yet. Direct children may be shared namespace roots.
pub fn validate_environment_path(root: &Path, destination: &Path) -> Result<()> {
    let (absolute_root, absolute_path) = absolute_paths(root, destination)?;
    let namespace = absolute_path
        .strip_prefix(&absolute_root)
        .ok()
        .and_then(|path| path.components().next())
        .and_then(|component| component.as_os_str().to_str());
    if namespace.is_some_and(|name| {
        [".legacy-setup", ".legacy-install-locks"]
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
    }) {
        return Err(Error::validation(
            "Runtime environment overlaps setup ownership metadata",
        ));
    }
    if confined_environment_path_exists(&absolute_root, &absolute_path)? && !destination.is_dir() {
        return Err(Error::validation(
            "Runtime environment destination must be a directory",
        ));
    }
    Ok(())
}

fn absolute_paths(root: &Path, destination: &Path) -> Result<(PathBuf, PathBuf)> {
    if destination
        .components()
        .any(|part| part == Component::ParentDir)
    {
        return Err(Error::validation(
            "Runtime environment path contains a parent component",
        ));
    }
    Ok((
        absolute_runtime_root(root)?,
        std::path::absolute(destination).map_err(io_error)?,
    ))
}

pub(crate) fn absolute_runtime_root(root: &Path) -> Result<PathBuf> {
    // Drop a trailing separator without resolving a possible symlink.
    Ok(std::path::absolute(root)
        .map_err(io_error)?
        .components()
        .collect())
}

fn confined_environment_path_exists(root: &Path, destination: &Path) -> Result<bool> {
    let (root, destination) = absolute_paths(root, destination)?;
    let relative = destination.strip_prefix(&root).map_err(|_| {
        Error::validation("Runtime environment must remain under the runtime environment root")
    })?;
    if relative.components().count() < 2
        || relative.starts_with("lifecycle-generations")
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(Error::validation(
            "Runtime environment destination must be a directory below a namespace",
        ));
    }
    match root.symlink_metadata() {
        Ok(metadata) if !metadata.is_dir() => {
            return Err(Error::validation(
                "Runtime environment root must be a real directory",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(Error::io(error.to_string())),
    }
    checked_path_exists(&root, &destination)
}

/// Check an already lexically confined path without following any descendant
/// symlinks, including a dangling link or a link in an intermediate directory.
pub(crate) fn checked_path_exists(root: &Path, path: &Path) -> Result<bool> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| Error::validation("Runtime path is outside its allowed directory"))?;
    let mut current = root.to_path_buf();
    for part in relative.components() {
        current.push(part);
        match current.symlink_metadata() {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(Error::validation("Runtime path contains a symbolic link"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(Error::io(error.to_string())),
        }
    }
    Ok(true)
}

pub fn pack_environment_path(root: &Path, pack_ref: &str, suffix: &str) -> Result<PathBuf> {
    validate_legacy_pack_namespace(pack_ref)?;
    if suffix.contains(['/', '\\', ':', '\0'])
        || !matches!(
            Path::new(suffix).components().next(),
            Some(Component::Normal(_))
        )
    {
        return Err(Error::validation("Invalid runtime environment name"));
    }
    let destination = root.join(pack_ref).join(suffix);
    validate_environment_path(root, &destination)?;
    Ok(destination)
}

pub(crate) fn validate_legacy_pack_namespace(pack_ref: &str) -> Result<()> {
    crate::schema::RefValidator::validate_pack_ref(pack_ref)?;
    if matches!(pack_ref, "sha256" | "lifecycle-generations") {
        return Err(Error::validation(
            "Legacy runtime path overlaps a shared runtime namespace",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_parent_beneath(
    root: &Path,
    path: &Path,
    follow_root: bool,
) -> Result<(rustix::fd::OwnedFd, std::ffi::OsString)> {
    use rustix::fs::{open, openat, Mode, OFlags};

    let root = absolute_runtime_root(root)?;
    let path = std::path::absolute(path).map_err(io_error)?;
    let relative = path
        .strip_prefix(&root)
        .map_err(|_| Error::validation("Runtime path is outside its allowed directory"))?;
    let leaf = relative
        .file_name()
        .ok_or_else(|| Error::validation("Runtime path has no file name"))?;
    let flags = OFlags::DIRECTORY | OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let root_flags = if follow_root {
        flags - OFlags::NOFOLLOW
    } else {
        flags
    };
    let mut directory = open(&root, root_flags, Mode::empty()).map_err(io_error)?;
    if let Some(parent) = relative.parent() {
        for part in parent.components() {
            let Component::Normal(part) = part else {
                return Err(Error::validation("Invalid runtime path component"));
            };
            directory = openat(&directory, part, flags, Mode::empty()).map_err(io_error)?;
        }
    }
    Ok((directory, leaf.to_owned()))
}

fn io_error(error: impl std::fmt::Display) -> Error {
    Error::io(error.to_string())
}

pub(crate) fn open_pack_file(root: &Path, path: &Path) -> Result<std::fs::File> {
    open_runtime_file(root, path, true)
}

pub(crate) fn open_runtime_file(
    root: &Path,
    path: &Path,
    follow_root: bool,
) -> Result<std::fs::File> {
    #[cfg(target_os = "linux")]
    let file = {
        use rustix::fs::{openat, Mode, OFlags};
        let (directory, leaf) = open_parent_beneath(root, path, follow_root)?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = openat(&directory, &leaf, flags, Mode::empty()).map_err(io_error)?;
        std::fs::File::from(fd)
    };
    #[cfg(not(target_os = "linux"))]
    let file = {
        let _ = (root, follow_root);
        std::fs::File::open(path).map_err(io_error)?
    };
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(Error::validation(
            "Runtime input must be a regular pack file",
        ));
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
pub(crate) fn open_runtime_working_directory(
    root: &Path,
    path: &Path,
    follow_root: bool,
) -> Result<rustix::fd::OwnedFd> {
    use rustix::fs::{open, openat, Mode, OFlags};

    let flags = OFlags::DIRECTORY | OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    if path == root {
        let flags = if follow_root {
            flags - OFlags::NOFOLLOW
        } else {
            flags
        };
        return open(root, flags, Mode::empty()).map_err(io_error);
    }
    let (directory, leaf) = open_parent_beneath(root, path, follow_root)?;
    openat(directory, leaf, flags, Mode::empty()).map_err(io_error)
}

/// Remove a legacy environment, anchored to its checked parent on Linux.
pub fn remove_environment_directory(root: &Path, destination: &Path) -> Result<()> {
    validate_environment_path(root, destination)?;
    if !destination.exists() {
        return Ok(());
    }
    remove_runtime_directory(root, destination)
}

/// Remove a directory whose ownership and path have already been validated.
pub(crate) fn remove_runtime_directory(root: &Path, destination: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let (directory, leaf) = open_parent_beneath(root, destination, false)?;
        let anchored = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())).join(leaf);
        std::fs::remove_dir_all(anchored).map_err(io_error)?;
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = root;
        std::fs::remove_dir_all(destination).map_err(io_error)?;
    }
    Ok(())
}

/// Rename a checked directory within its parent without following parent links.
pub(crate) fn rename_runtime_directory(
    root: &Path,
    source: &Path,
    destination: &Path,
) -> Result<()> {
    let name = destination
        .file_name()
        .filter(|_| source.parent() == destination.parent())
        .ok_or_else(|| Error::validation("Runtime directory rename must stay in its parent"))?;
    #[cfg(target_os = "linux")]
    {
        let (directory, leaf) = open_parent_beneath(root, source, false)?;
        rustix::fs::renameat(&directory, leaf, &directory, name).map_err(io_error)?;
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (root, name);
        std::fs::rename(source, destination).map_err(io_error)?;
    }
    Ok(())
}

/// Keep legacy installer filesystem ownership independent of its database lease.
pub(crate) fn lock_legacy_install(
    root: &Path,
    pack_ref: &str,
    create: bool,
) -> Result<Option<RuntimeEnvironmentLock>> {
    use std::fs::TryLockError;

    validate_legacy_pack_namespace(pack_ref)?;
    let directory = root.join(".legacy-install-locks");
    let path = directory.join(pack_ref);
    let exists = confined_environment_path_exists(root, &path)?;
    if !exists && !create {
        return Ok(None);
    }
    if create {
        crate::utils::create_shared_dir_all_sync(&directory).map_err(io_error)?;
    }
    let lock = open_setup_lock_file(root, &path, create)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(RuntimeEnvironmentLock(lock))),
        Err(TryLockError::WouldBlock) => Err(Error::validation(
            "A legacy installer still owns this pack's environment",
        )),
        Err(TryLockError::Error(error)) => Err(io_error(error)),
    }
}

fn open_setup_lock_file(root: &Path, path: &Path, create: bool) -> Result<std::fs::File> {
    confined_environment_path_exists(root, path)?;
    #[cfg(target_os = "linux")]
    let (lock, created) = {
        use rustix::fs::{openat, Mode, OFlags};
        let (parent, leaf) = open_parent_beneath(root, path, false)?;
        let flags = OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let open = |new| {
            let flags = flags
                | if new {
                    OFlags::CREATE | OFlags::EXCL
                } else {
                    OFlags::empty()
                };
            openat(&parent, &leaf, flags, Mode::from_bits_truncate(0o660))
                .map(std::fs::File::from)
                .map_err(std::io::Error::from)
        };
        open_or_create_setup_lock(create, open)?
    };
    #[cfg(not(target_os = "linux"))]
    let (lock, created) = open_or_create_setup_lock(create, |new| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(new)
            .open(path)
    })?;
    if !lock.metadata().map_err(io_error)?.is_file() {
        return Err(Error::validation(
            "Runtime setup lock must be a regular file",
        ));
    }
    #[cfg(unix)]
    if created {
        use std::os::unix::fs::PermissionsExt;
        lock.set_permissions(std::fs::Permissions::from_mode(0o660))
            .map_err(io_error)?;
    }
    #[cfg(not(unix))]
    let _ = created;
    Ok(lock)
}

fn open_or_create_setup_lock(
    create: bool,
    open: impl Fn(bool) -> std::io::Result<std::fs::File>,
) -> Result<(std::fs::File, bool)> {
    if create {
        match open(true) {
            Ok(file) => return Ok((file, true)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok((open(false).map_err(io_error)?, false))
}

pub(crate) struct RuntimeEnvironmentLock(std::fs::File);

impl Drop for RuntimeEnvironmentLock {
    fn drop(&mut self) {
        // On Unix a concurrently forked child can briefly share this file
        // description until exec. Release ownership even if that copy is open.
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "Failed to release runtime environment lock");
        }
    }
}

/// Holds a shared reservation while a legacy environment is in use.
pub struct RuntimeEnvironmentReader {
    _locks: Vec<RuntimeEnvironmentLock>,
    root: PathBuf,
    state: PathBuf,
}

impl RuntimeEnvironmentReader {
    pub fn reserve_execution(self) -> Result<RuntimeEnvironmentExecution> {
        let active = self.state.join("active");
        confined_environment_path_exists(&self.root, &active)?;
        crate::utils::create_shared_dir_all_sync(&active).map_err(io_error)?;
        let marker = active.join(uuid::Uuid::new_v4().to_string());
        create_environment_setup_fence(&self.root, &marker, b"")?;
        Ok(RuntimeEnvironmentExecution {
            reader: self,
            marker,
            clear_on_drop: true,
        })
    }
}

/// Keep an action's destination fenced if the process owner cannot confirm shutdown.
pub struct RuntimeEnvironmentExecution {
    reader: RuntimeEnvironmentReader,
    marker: PathBuf,
    clear_on_drop: bool,
}

impl RuntimeEnvironmentExecution {
    pub fn started(&mut self) {
        self.clear_on_drop = false;
    }

    pub fn confirm_shutdown(mut self) -> Result<()> {
        self.clear_on_drop = false;
        remove_environment_setup_fence(&self.reader.root, &self.marker)
    }
}

impl Drop for RuntimeEnvironmentExecution {
    fn drop(&mut self) {
        if self.clear_on_drop {
            if let Err(error) = remove_environment_setup_fence(&self.reader.root, &self.marker) {
                tracing::warn!(%error, "Failed to remove an unused runtime action marker");
            }
        }
    }
}

/// Holds an exclusive reservation through setup and through any deferred cleanup.
pub struct RuntimeEnvironmentWriter {
    _locks: Vec<RuntimeEnvironmentLock>,
    root: PathBuf,
    pending: PathBuf,
}

impl RuntimeEnvironmentWriter {
    /// Persist the reservation before an in-place command starts. If the owner
    /// cannot confirm shutdown, dropping the lock leaves this marker in place.
    pub fn mark_pending(&self) -> Result<()> {
        create_environment_setup_fence(&self.root, &self.pending, b"")
    }

    /// Record the generated sibling name before any setup command can use it.
    pub fn mark_staged_pending(&self, staging: &Path) -> Result<()> {
        let name = staging
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| {
                name.strip_prefix(".runtime.")
                    .and_then(|name| name.strip_suffix(".tmp"))
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            })
            .ok_or_else(|| Error::validation("Invalid runtime staging directory name"))?;
        create_environment_setup_fence(
            &self.root,
            &self.pending,
            format!("staged {name}\n").as_bytes(),
        )
    }

    pub fn clear_pending(&self) -> Result<()> {
        remove_environment_setup_fence(&self.root, &self.pending)
    }
}

pub fn try_write_runtime_environment(
    root: &Path,
    path: &Path,
) -> Result<Option<RuntimeEnvironmentWriter>> {
    Ok(
        try_environment_locks(root, path, true)?.map(|(root, state, locks)| {
            RuntimeEnvironmentWriter {
                _locks: locks,
                root,
                pending: state.join("pending"),
            }
        }),
    )
}

pub fn try_read_runtime_environment(
    root: &Path,
    path: &Path,
) -> Result<Option<RuntimeEnvironmentReader>> {
    Ok(
        try_environment_locks(root, path, false)?.map(|(root, state, locks)| {
            RuntimeEnvironmentReader {
                _locks: locks,
                root,
                state,
            }
        }),
    )
}

pub(crate) fn lock_legacy_namespace_for_removal(
    root: &Path,
    pack_ref: &str,
) -> Result<RuntimeEnvironmentLock> {
    validate_legacy_pack_namespace(pack_ref)?;
    let state = root.join(".legacy-setup/children").join(pack_ref);
    let lock = try_runtime_lock_file(root, &state.join("namespace.lock"), true)?
        .ok_or_else(|| Error::InvalidState("Runtime environment namespace is in use".into()))?;
    require_no_pending_descendants(root, &state, true)?;
    Ok(lock)
}

fn try_environment_locks(
    root: &Path,
    path: &Path,
    write: bool,
) -> Result<Option<(PathBuf, PathBuf, Vec<RuntimeEnvironmentLock>)>> {
    validate_environment_path(root, path)?;
    let (root, path) = absolute_paths(root, path)?;
    let mut parts = path
        .strip_prefix(&root)
        .map_err(io_error)?
        .components()
        .peekable();
    let namespace = parts
        .next()
        .ok_or_else(|| Error::validation("Runtime environment has no namespace"))?;
    let mut state = root
        .join(".legacy-setup/children")
        .join(namespace.as_os_str());
    let Some(namespace_lock) = try_runtime_lock_file(&root, &state.join("namespace.lock"), false)?
    else {
        return Ok(None);
    };
    let mut locks = vec![namespace_lock];
    // Let the filesystem compare names, including case-insensitive spellings of
    // empty destinations. Hold ancestors shared so exclusive access to a
    // destination also excludes live descendant reservations.
    while let Some(part) = parts.next() {
        state.push("children");
        state.push(part.as_os_str());
        let target = parts.peek().is_none();
        let Some(lock) = try_environment_lock(&root, &state, write && target)? else {
            return Ok(None);
        };
        locks.push(lock);
        // Readers reserve their target subtree. Writers register intent at
        // each ancestor before taking the target exclusively.
        if write != target {
            let Some(lock) = try_subtree_access(&root, &state, write)? else {
                return Ok(None);
            };
            locks.push(lock);
        }
        if write {
            require_no_active_actions(&root, &state)?;
        }
    }
    require_no_pending_descendants(&root, &state, write)?;
    Ok(Some((root, state, locks)))
}

fn try_subtree_access(
    root: &Path,
    state: &Path,
    descendant_writer: bool,
) -> Result<Option<RuntimeEnvironmentLock>> {
    let (own, conflicting) = if descendant_writer {
        ("subtree-writers.lock", "subtree-readers.lock")
    } else {
        ("subtree-readers.lock", "subtree-writers.lock")
    };
    // Publish our shared reservation before testing the opposing mode. If
    // both modes arrive together, at most one can finish this check while
    // its own reservation is held.
    let Some(held) = try_runtime_lock_file(root, &state.join(own), false)? else {
        return Ok(None);
    };
    let Some(_opposing) = try_runtime_lock_file(root, &state.join(conflicting), true)? else {
        return Ok(None);
    };
    Ok(Some(held))
}

/// The caller excludes subtree writers before scanning.
fn require_no_pending_descendants(root: &Path, state: &Path, removing: bool) -> Result<()> {
    let mut remaining = vec![state.join("children")];
    while let Some(children) = remaining.pop() {
        if !confined_environment_path_exists(root, &children)? {
            continue;
        }
        for child in std::fs::read_dir(children).map_err(io_error)? {
            let child = child.map_err(io_error)?;
            if !child.file_type().map_err(io_error)?.is_dir() {
                return Err(Error::validation(
                    "Runtime setup state contains an invalid directory",
                ));
            }
            let state = child.path();
            if confined_environment_path_exists(root, &state.join("pending"))? {
                return Err(Error::InvalidState(
                    "A descendant runtime environment requires confirmed setup cleanup".into(),
                ));
            }
            if removing {
                require_no_active_actions(root, &state)?;
            }
            remaining.push(state.join("children"));
        }
    }
    Ok(())
}

fn require_no_active_actions(root: &Path, state: &Path) -> Result<()> {
    let active = state.join("active");
    if confined_environment_path_exists(root, &active)?
        && std::fs::read_dir(active)
            .map_err(io_error)?
            .next()
            .transpose()
            .map_err(io_error)?
            .is_some()
    {
        return Err(Error::InvalidState(
            "Runtime environment requires confirmed action shutdown".into(),
        ));
    }
    Ok(())
}

fn try_environment_lock(
    root: &Path,
    state: &Path,
    write: bool,
) -> Result<Option<RuntimeEnvironmentLock>> {
    let lock = try_runtime_lock_file(root, &state.join("owner.lock"), write)?;
    if lock.is_some() && confined_environment_path_exists(root, &state.join("pending"))? {
        return Err(Error::InvalidState(
            "Runtime environment requires confirmed setup cleanup".into(),
        ));
    }
    Ok(lock)
}

fn try_runtime_lock_file(
    root: &Path,
    lock_path: &Path,
    write: bool,
) -> Result<Option<RuntimeEnvironmentLock>> {
    use std::fs::TryLockError;

    confined_environment_path_exists(root, lock_path)?;
    let directory = lock_path
        .parent()
        .ok_or_else(|| Error::validation("Runtime lock has no parent directory"))?;
    crate::utils::create_shared_dir_all_sync(directory).map_err(io_error)?;
    let lock = open_setup_lock_file(root, lock_path, true)?;
    let locked = if write {
        lock.try_lock()
    } else {
        lock.try_lock_shared()
    };
    match locked {
        Ok(()) => Ok(Some(RuntimeEnvironmentLock(lock))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(io_error(error)),
    }
}

/// Reserve the legacy setup name without following links or replacing another attempt.
fn create_environment_setup_fence(root: &Path, fence: &Path, contents: &[u8]) -> Result<()> {
    confined_environment_path_exists(root, fence)?;
    #[cfg(target_os = "linux")]
    let mut marker = {
        use rustix::fs::{openat, Mode, OFlags};
        let (parent, leaf) = open_parent_beneath(root, fence, false)?;
        std::fs::File::from(
            openat(
                &parent,
                leaf,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(io_error)?,
        )
    };
    #[cfg(not(target_os = "linux"))]
    let mut marker = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(fence)
        .map_err(io_error)?;
    marker.write_all(contents).map_err(io_error)
}

fn remove_environment_setup_fence(root: &Path, fence: &Path) -> Result<()> {
    confined_environment_path_exists(root, fence)?;
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{unlinkat, AtFlags};
        let (parent, leaf) = open_parent_beneath(root, fence, false)?;
        unlinkat(&parent, leaf, AtFlags::empty()).map_err(io_error)?;
    }
    #[cfg(not(target_os = "linux"))]
    std::fs::remove_file(fence).map_err(io_error)?;
    Ok(())
}

/// Move an incomplete or obsolete legacy environment to a unique sibling
/// before releasing its name for a subsequent setup attempt.
pub fn quarantine_environment_directory(
    root: &Path,
    destination: &Path,
) -> Result<Option<PathBuf>> {
    validate_environment_path(root, destination)?;
    if !destination.exists() {
        return Ok(None);
    }
    let quarantine = destination.with_file_name(format!(".runtime.{}.tmp", uuid::Uuid::new_v4()));
    rename_runtime_directory(root, destination, &quarantine)?;
    Ok(Some(quarantine))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::runtime::{DependencyConfig, RuntimeExecutionConfig};

    #[test]
    fn legacy_environment_reservations_exclude_writers_and_keep_unconfirmed_paths_reserved() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("example/python");
        let reader = try_read_runtime_environment(root.path(), &path)
            .unwrap()
            .unwrap();
        assert!(try_read_runtime_environment(root.path(), &path)
            .unwrap()
            .is_some());
        assert!(try_write_runtime_environment(root.path(), &path)
            .unwrap()
            .is_none());
        drop(reader);

        let writer = try_write_runtime_environment(root.path(), &path)
            .unwrap()
            .unwrap();
        assert!(try_read_runtime_environment(root.path(), &path)
            .unwrap()
            .is_none());
        writer.mark_pending().unwrap();
        drop(writer);
        assert!(matches!(
            try_write_runtime_environment(root.path(), &path),
            Err(Error::InvalidState(_))
        ));
        assert!(matches!(
            try_read_runtime_environment(root.path(), &path),
            Err(Error::InvalidState(_))
        ));
        assert!(
            try_write_runtime_environment(root.path(), &root.path().join("example/node"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn ancestor_removal_respects_live_and_unconfirmed_descendant_setups() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let parent = root.join("example/python");
        let child = parent.join("extra");
        std::fs::create_dir_all(&child).unwrap();
        let writer = try_write_runtime_environment(root, &child)
            .unwrap()
            .unwrap();
        assert!(try_write_runtime_environment(root, &parent)
            .unwrap()
            .is_none());
        assert!(try_read_runtime_environment(root, &parent)
            .unwrap()
            .is_none());
        writer.mark_pending().unwrap();
        drop(writer);

        let ancestor = try_write_runtime_environment(root, &parent);
        assert!(matches!(ancestor, Err(Error::InvalidState(ref message))
            if message.contains("descendant")));
        assert!(
            matches!(try_read_runtime_environment(root, &parent), Err(Error::InvalidState(ref message))
            if message.contains("descendant"))
        );
        let removal =
            crate::runtime_cache::stage_pack_runtime_environment_removal(root, "example", &[]);
        assert!(matches!(removal, Err(Error::InvalidState(ref message))
            if message.contains("descendant")));
        assert!(child.is_dir());
        assert!(
            try_write_runtime_environment(root, &root.join("example/node"))
                .unwrap()
                .is_some()
        );
        assert!(
            try_read_runtime_environment(root, &root.join("example/node"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn subtree_readers_allow_other_readers_and_exclude_descendant_writers() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let parent = root.join("example/python");
        let child = parent.join("bin");
        let sibling = root.join("example/node");
        let first = try_read_runtime_environment(root, &parent)
            .unwrap()
            .unwrap();
        let second = try_read_runtime_environment(root, &parent)
            .unwrap()
            .unwrap();
        assert!(try_read_runtime_environment(root, &child)
            .unwrap()
            .is_some());
        assert!(try_write_runtime_environment(root, &child)
            .unwrap()
            .is_none());
        assert!(try_write_runtime_environment(root, &sibling)
            .unwrap()
            .is_some());
        drop(first);
        assert!(try_write_runtime_environment(root, &child)
            .unwrap()
            .is_none());
        drop(second);
        let writer = try_write_runtime_environment(root, &child)
            .unwrap()
            .unwrap();
        assert!(try_read_runtime_environment(root, &parent)
            .unwrap()
            .is_none());
        assert!(try_write_runtime_environment(root, &parent.join("lib"))
            .unwrap()
            .is_some());
        drop(writer);
        assert!(try_read_runtime_environment(root, &parent)
            .unwrap()
            .is_some());
    }

    #[test]
    fn action_markers_survive_unconfirmed_shutdown_and_block_overlapping_writes() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let parent = root.join("example/python");
        let action_path = parent.join("bin");
        let sibling = parent.join("lib");
        let reserve = || {
            try_read_runtime_environment(root, &action_path)
                .unwrap()
                .unwrap()
                .reserve_execution()
                .unwrap()
        };

        // A failed spawn or a process with confirmed shutdown leaves no fence.
        drop(reserve());
        let mut action = reserve();
        action.started();
        action.confirm_shutdown().unwrap();
        assert!(try_write_runtime_environment(root, &action_path)
            .unwrap()
            .is_some());

        let mut action = reserve();
        action.started();
        drop(action);
        for path in [&parent, &action_path, &action_path.join("nested")] {
            assert!(
                matches!(try_write_runtime_environment(root, path), Err(Error::InvalidState(ref message))
                if message.contains("confirmed action shutdown"))
            );
        }
        let removal =
            crate::runtime_cache::stage_pack_runtime_environment_removal(root, "example", &[]);
        assert!(matches!(removal, Err(Error::InvalidState(ref message))
            if message.contains("confirmed action shutdown")));
        assert!(try_read_runtime_environment(root, &action_path)
            .unwrap()
            .is_some());
        assert!(try_write_runtime_environment(root, &sibling)
            .unwrap()
            .is_some());
    }

    #[cfg(unix)]
    #[test]
    fn legacy_lock_files_allow_shared_group_access() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let _installer = lock_legacy_install(root, "example", true).unwrap().unwrap();
        let _writer = try_write_runtime_environment(root, &root.join("example/python"))
            .unwrap()
            .unwrap();
        for lock in [
            ".legacy-install-locks/example",
            ".legacy-setup/children/example/namespace.lock",
            ".legacy-setup/children/example/children/python/owner.lock",
        ] {
            assert_eq!(
                std::fs::metadata(root.join(lock))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o660
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn legacy_environment_releases_ownership_with_an_open_descriptor_copy() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("example/python");
        let writer = try_write_runtime_environment(root.path(), &path)
            .unwrap()
            .unwrap();
        let descriptor_copy = writer._locks.last().unwrap().0.try_clone().unwrap();
        drop(writer);
        assert!(try_read_runtime_environment(root.path(), &path)
            .unwrap()
            .is_some());
        drop(descriptor_copy);
    }

    #[cfg(windows)]
    #[test]
    fn windows_legacy_environment_reservation_matches_case_insensitive_destinations() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("demo/Python");
        let equivalent = root.path().join("DEMO/python");
        let writer = try_write_runtime_environment(root.path(), &first)
            .unwrap()
            .unwrap();
        assert!(!first.exists());
        assert!(try_write_runtime_environment(root.path(), &equivalent)
            .unwrap()
            .is_none());
        drop(writer);
        assert!(try_write_runtime_environment(root.path(), &equivalent)
            .unwrap()
            .is_some());
    }

    #[test]
    fn legacy_destination_requires_an_owned_subdirectory() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let environment = root.path().join("pack/python");
        for invalid in [
            root.path().to_path_buf(),
            root.path().join("pack"),
            root.path().join("pack/../neighbor/python"),
            outside.path().join("pack/python"),
        ] {
            assert!(validate_environment_path(root.path(), &invalid).is_err());
        }
        assert!(validate_environment_path(root.path(), &environment).is_ok());
        std::fs::create_dir_all(&environment).unwrap();
        remove_environment_directory(root.path(), &environment).unwrap();
        assert!(!environment.exists());
        assert!(outside.path().is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn legacy_destination_rejects_a_symlinked_root_with_or_without_separator() {
        let fixture = tempfile::tempdir().unwrap();
        let real = fixture.path().join("environments");
        std::fs::create_dir_all(real.join("pack/python")).unwrap();
        let link = fixture.path().join("linked");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let slash_link = PathBuf::from(format!("{}/", link.display()));
        for root in [link, slash_link] {
            assert!(validate_environment_path(&root, &root.join("pack/python")).is_err());
        }
        assert!(validate_environment_path(&real.join(""), &real.join("pack/python")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn legacy_destination_rejects_symlinked_namespace_before_removal() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("python")).unwrap();
        symlink(outside.path(), root.path().join("pack")).unwrap();
        assert!(
            remove_environment_directory(root.path(), &root.path().join("pack/python")).is_err()
        );
        assert!(outside.path().join("python").is_dir());
    }

    #[tokio::test]
    async fn legacy_manifest_accepts_nested_files_and_distinguishes_missing_inputs() {
        let pack = tempfile::tempdir().unwrap();
        std::fs::create_dir(pack.path().join("deps")).unwrap();
        let config = RuntimeExecutionConfig {
            dependencies: Some(DependencyConfig {
                manifest_file: "./deps/requirements.txt".into(),
                install_command: vec!["installer".into(), "{manifest_path}".into()],
            }),
            ..Default::default()
        };
        assert!(config
            .dependency_manifest_checksum(pack.path())
            .await
            .unwrap()
            .is_none());
        let manifest = pack.path().join("deps/requirements.txt");
        std::fs::write(&manifest, b"fixture").unwrap();
        assert_eq!(
            config
                .dependency_manifest_checksum(pack.path())
                .await
                .unwrap()
                .unwrap(),
            crate::runtime_cache::sha256_bytes(b"fixture"),
        );
        assert_eq!(
            Path::new(&config.build_template_vars(pack.path())["manifest_path"]),
            manifest
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_manifest_rejects_links_and_outside_paths_before_hashing() {
        use std::os::unix::fs::symlink;

        let pack = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("manifest");
        std::fs::write(&outside_file, b"unrelated fixture").unwrap();
        symlink(&outside_file, pack.path().join("linked-leaf")).unwrap();
        symlink(outside.path(), pack.path().join("linked-parent")).unwrap();
        let mut config = RuntimeExecutionConfig::default();
        for path in [
            outside_file.to_str().unwrap(),
            "../manifest",
            "linked-leaf",
            "linked-parent/manifest",
            ".",
        ] {
            config.dependencies = Some(DependencyConfig {
                manifest_file: path.into(),
                install_command: vec!["installer".into()],
            });
            assert!(config
                .dependency_manifest_checksum(pack.path())
                .await
                .is_err());
            assert!(!config
                .build_template_vars(pack.path())
                .contains_key("manifest_path"));
        }
    }
}
