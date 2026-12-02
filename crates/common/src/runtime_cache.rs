use crate::runtime_paths::{
    checked_path_exists, lock_legacy_install, lock_legacy_namespace_for_removal,
    remove_runtime_directory, rename_runtime_directory, RuntimeEnvironmentLock,
};
use crate::{Error, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub const RUNTIME_CACHE_FORMAT_VERSION: &str = "1";
pub const READY_MARKER: &str = ".attune-runtime-ready";
pub const PACK_REF_MARKER: &str = ".attune-pack-ref";
pub const RUNTIME_ENVIRONMENT_CLEANUP_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_secs(1);

/// Runtime commands can create files in a staging tree. Open metadata without
/// following links or blocking on a FIFO that a build left behind.
pub fn read_runtime_marker(path: &Path) -> io::Result<String> {
    const MAX_MARKER_BYTES: u64 = 4096;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid runtime marker",
        ));
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid runtime marker",
        ));
    }
    let mut marker = String::new();
    file.take(MAX_MARKER_BYTES + 1)
        .read_to_string(&mut marker)?;
    if marker.len() as u64 > MAX_MARKER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Oversized runtime marker",
        ));
    }
    Ok(marker)
}

/// Replace a marker atomically. In particular, do not open a link planted at
/// the marker path by a preparation command.
pub fn write_runtime_marker(path: &Path, value: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Runtime marker has no parent directory"))?;
    let mut staging = runtime_marker_staging(parent)?;
    staging.write_all(value.as_bytes())?;
    staging.persist(path)?;
    Ok(())
}

fn runtime_marker_staging(parent: &Path) -> io::Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".attune-marker-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    builder.tempfile_in(parent)
}

pub fn pack_runtime_environment_relative_paths(
    root: &Path,
    recorded_paths: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let mut relative_paths = Vec::with_capacity(recorded_paths.len());
    for path in recorded_paths {
        let relative = path.strip_prefix(root).map_err(|_| {
            Error::validation(format!(
                "Runtime environment path {} is outside the runtime environment root",
                path.display()
            ))
        })?;
        if relative.components().count() < 2
            || relative.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return Err(Error::validation(format!(
                "Recorded runtime environment path {} is too broad to purge",
                path.display()
            )));
        }
        if !relative_paths.contains(&relative.to_path_buf()) {
            relative_paths.push(relative.to_path_buf());
        }
    }
    Ok(relative_paths)
}

pub fn purge_pack_runtime_environments(
    root: &Path,
    pack_ref: &str,
    recorded_paths: &[PathBuf],
) -> Result<usize> {
    let _locks = lock_pack_environment_removal(root, pack_ref)?;
    let mut validated = validated_pack_runtime_paths(root, pack_ref, recorded_paths)?;
    validated.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    let mut removed = 0;
    for path in validated {
        if path.exists() {
            remove_runtime_directory(root, &path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

pub struct RuntimeEnvironmentRemoval {
    root: PathBuf,
    staged: Vec<(PathBuf, PathBuf)>,
    committed: bool,
    _locks: Vec<RuntimeEnvironmentLock>,
}

impl RuntimeEnvironmentRemoval {
    pub fn finalize_after_commit(&mut self) -> Result<usize> {
        self.committed = true;
        let mut removed = 0;
        for (_, backup) in &self.staged {
            if backup.exists() {
                remove_runtime_directory(&self.root, backup)?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

impl Drop for RuntimeEnvironmentRemoval {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (destination, backup) in self.staged.iter().rev() {
            if backup.exists() && !destination.exists() {
                let _ = rename_runtime_directory(&self.root, backup, destination);
            }
        }
    }
}

pub fn stage_pack_runtime_environment_removal(
    root: &Path,
    pack_ref: &str,
    recorded_paths: &[PathBuf],
) -> Result<RuntimeEnvironmentRemoval> {
    let locks = lock_pack_environment_removal(root, pack_ref)?;
    let mut paths = validated_pack_runtime_paths(root, pack_ref, recorded_paths)?;
    paths.sort_by_key(|path| path.components().count());
    let mut top_level_paths = Vec::new();
    for path in paths {
        if !top_level_paths
            .iter()
            .any(|parent: &PathBuf| path.starts_with(parent))
        {
            top_level_paths.push(path);
        }
    }

    let mut removal = RuntimeEnvironmentRemoval {
        root: root.to_path_buf(),
        staged: Vec::with_capacity(top_level_paths.len()),
        committed: false,
        _locks: locks,
    };
    for destination in top_level_paths {
        let file_name = destination
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("runtime");
        let backup =
            destination.with_file_name(format!(".{file_name}.{}.deleting", uuid::Uuid::new_v4()));
        rename_runtime_directory(root, &destination, &backup)?;
        removal.staged.push((destination, backup));
    }
    Ok(removal)
}

fn lock_pack_environment_removal(
    root: &Path,
    pack_ref: &str,
) -> Result<Vec<RuntimeEnvironmentLock>> {
    if matches!(pack_ref, "sha256" | "lifecycle-generations") {
        return Ok(Vec::new());
    }
    let mut locks: Vec<_> = lock_legacy_install(root, pack_ref, false)?
        .into_iter()
        .collect();
    locks.push(lock_legacy_namespace_for_removal(root, pack_ref)?);
    Ok(locks)
}

fn validated_pack_runtime_paths(
    root: &Path,
    pack_ref: &str,
    recorded_paths: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    crate::schema::RefValidator::validate_pack_ref(pack_ref)?;
    if !root.exists() {
        return Ok(Vec::new());
    }
    if fs::symlink_metadata(root).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(Error::validation(
            "Refusing to purge a symlinked runtime environment root",
        ));
    }

    let root = std::path::absolute(root).map_err(|error| {
        Error::io(format!(
            "Failed to resolve runtime environment root {}: {error}",
            root.display()
        ))
    })?;
    let mut candidates = Vec::with_capacity(recorded_paths.len() + 1);
    if !matches!(pack_ref, "sha256" | "lifecycle-generations") {
        candidates.push((root.join(pack_ref), true));
    }
    candidates.extend(recorded_paths.iter().cloned().map(|path| (path, false)));
    let cache_root = root.join("sha256");
    // This is opportunistic discovery. Explicit recorded paths are validated below.
    let discovered = matches!(checked_path_exists(&root, &cache_root), Ok(true))
        .then(|| fs::read_dir(&cache_root).ok())
        .flatten();
    if let Some(entries) = discovered {
        for entry in entries.flatten() {
            let path = entry.path();
            if is_cache_digest_directory(&path)
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
                && cache_owned_by(&path, pack_ref)
            {
                candidates.push((path, false));
            }
        }
    }

    let mut validated = Vec::new();
    for (candidate, allow_direct_child) in candidates {
        let candidate =
            std::path::absolute(candidate).map_err(|error| Error::io(error.to_string()))?;
        let relative = candidate.strip_prefix(&root).map_err(|_| {
            Error::validation(format!(
                "Runtime environment path {} is outside the runtime environment root",
                candidate.display()
            ))
        })?;
        let depth = relative.components().count();
        if depth < if allow_direct_child { 1 } else { 2 }
            || relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(Error::validation(format!(
                "Recorded runtime environment path {} is too broad to purge",
                candidate.display()
            )));
        }
        if !checked_path_exists(&root, &candidate)? {
            continue;
        }
        if relative.starts_with("sha256") && depth == 2 && is_cache_digest_directory(&candidate) {
            // Older coordinated builds might have been published without an
            // ownership marker. Leave any unowned entry for offline cleanup.
            if !cache_owned_by(&candidate, pack_ref) {
                continue;
            }
        } else if matches!(pack_ref, "sha256" | "lifecycle-generations")
            || relative.starts_with("lifecycle-generations")
            || !relative.starts_with(pack_ref)
        {
            return Err(Error::validation(
                "Runtime environment path does not belong to the pack",
            ));
        }
        if !candidate.is_dir() {
            return Err(Error::validation(
                "Runtime environment path must be a directory",
            ));
        }
        if !validated.contains(&candidate) {
            validated.push(candidate);
        }
    }
    Ok(validated)
}

fn cache_owned_by(path: &Path, pack_ref: &str) -> bool {
    read_runtime_marker(&path.join(PACK_REF_MARKER)).is_ok_and(|owner| owner.trim() == pack_ref)
}

fn is_cache_digest_directory(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| validate_digest(name, "runtime cache").is_ok())
}

pub fn write_runtime_cache_owner(path: &Path, pack_ref: &str) -> Result<()> {
    crate::schema::RefValidator::validate_pack_ref(pack_ref)?;
    let marker = path.join(PACK_REF_MARKER);
    if cache_owned_by(path, pack_ref) {
        return Ok(());
    }
    let mut staging = runtime_marker_staging(path).map_err(|error| Error::io(error.to_string()))?;
    staging
        .write_all(pack_ref.as_bytes())
        .map_err(|error| Error::io(error.to_string()))?;
    match staging.persist_noclobber(marker) {
        Ok(_) => Ok(()),
        Err(_) if cache_owned_by(path, pack_ref) => Ok(()),
        Err(error) => Err(Error::io(format!(
            "Failed to record runtime cache owner: {error}"
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeCacheKey {
    digest: String,
}

impl RuntimeCacheKey {
    pub fn new(
        release_digest: &str,
        dependency_digest: &str,
        runtime_name: &str,
        runtime_version: &str,
        worker_image_format: &str,
    ) -> Result<Self> {
        validate_digest(release_digest, "release")?;
        validate_digest(dependency_digest, "dependency")?;
        let platform = format!(
            "{}:{}:{}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            target_libc()
        );
        let mut hasher = Sha256::new();
        for value in [
            RUNTIME_CACHE_FORMAT_VERSION,
            release_digest,
            dependency_digest,
            runtime_name,
            runtime_version,
            &platform,
            worker_image_format,
        ] {
            hasher.update(value.len().to_le_bytes());
            hasher.update(value.as_bytes());
        }
        Ok(Self {
            digest: hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        })
    }

    pub fn for_sensor(
        release_digest: &str,
        dependency_digest: &str,
        runtime_name: &str,
        runtime_version: &str,
        worker_image_format: &str,
        config: &crate::models::runtime::RuntimeExecutionConfig,
    ) -> Result<Self> {
        let mut key = Self::new(
            release_digest,
            dependency_digest,
            runtime_name,
            runtime_version,
            worker_image_format,
        )?;
        let fingerprint =
            serde_jcs::to_vec(&("sensor-config-v1", &key.digest, config)).map_err(|error| {
                Error::validation(format!("Cannot fingerprint sensor runtime: {error}"))
            })?;
        key.digest = sha256_bytes(&fingerprint);
        Ok(key)
    }

    pub fn path(&self, base: &Path) -> PathBuf {
        base.join("sha256").join(&self.digest)
    }

    pub fn is_ready(&self, path: &Path) -> bool {
        read_runtime_marker(&path.join(READY_MARKER)).is_ok_and(|value| value.trim() == self.digest)
    }

    pub fn write_ready_marker(&self, path: &Path) -> std::io::Result<()> {
        write_runtime_marker(&path.join(READY_MARKER), &self.digest)
    }

    pub fn write_candidate_owner(path: &Path, pack_ref: &str) -> Result<()> {
        crate::schema::RefValidator::validate_pack_ref(pack_ref)?;
        write_runtime_marker(&path.join(PACK_REF_MARKER), pack_ref).map_err(|error| {
            Error::io(format!(
                "Failed to record runtime cache candidate owner: {error}"
            ))
        })
    }

    pub fn write_pack_ref_marker(&self, path: &Path, pack_ref: &str) -> Result<()> {
        write_runtime_cache_owner(path, pack_ref)
    }

    pub fn temporary_sibling(&self, destination: &Path) -> Result<PathBuf> {
        let parent = destination
            .parent()
            .ok_or_else(|| Error::validation("Runtime cache destination has no parent"))?;
        Ok(parent.join(format!(".{}.{}.tmp", self.digest, uuid::Uuid::new_v4())))
    }

    pub fn publish(&self, temporary: &Path, destination: &Path) -> std::io::Result<()> {
        if !self.is_ready(temporary) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "runtime cache candidate is not validated",
            ));
        }
        match std::fs::rename(temporary, destination) {
            Ok(()) => Ok(()),
            Err(_) if self.is_ready(destination) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn validate_digest(value: &str, label: &str) -> Result<()> {
    if value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(())
    } else {
        Err(Error::validation(format!(
            "Runtime cache {label} digest must be lowercase SHA-256"
        )))
    }
}

fn target_libc() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        "other"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_runtime_paths_cannot_transfer_pack_ownership() {
        let root = tempfile::tempdir().unwrap();
        let retained = root.path().join("retained/python");
        let foreign = root.path().join("sha256").join("a".repeat(64));
        let unowned = root.path().join("sha256").join("b".repeat(64));
        for path in [&retained, &foreign, &unowned] {
            fs::create_dir_all(path).unwrap();
        }
        write_runtime_cache_owner(&foreign, "retained").unwrap();
        assert!(write_runtime_cache_owner(&foreign, "removed").is_err());
        assert!(stage_pack_runtime_environment_removal(
            root.path(),
            "removed",
            std::slice::from_ref(&retained)
        )
        .is_err());
        assert_eq!(
            purge_pack_runtime_environments(
                root.path(),
                "removed",
                &[foreign.clone(), unowned.clone()]
            )
            .unwrap(),
            0,
        );
        assert!(retained.is_dir());
        assert!(foreign.is_dir());
        assert!(unowned.is_dir());
    }

    #[test]
    fn legacy_pack_cleanup_preserves_shared_runtime_namespaces() {
        let root = tempfile::tempdir().unwrap();
        let generation = root.path().join("lifecycle-generations/generation");
        let cache = root.path().join("sha256/cache");
        fs::create_dir_all(&generation).unwrap();
        fs::create_dir_all(&cache).unwrap();
        assert_eq!(
            purge_pack_runtime_environments(root.path(), "sha256", &[]).unwrap(),
            0
        );
        assert_eq!(
            purge_pack_runtime_environments(root.path(), "lifecycle-generations", &[]).unwrap(),
            0
        );
        assert!(purge_pack_runtime_environments(
            root.path(),
            "pack",
            std::slice::from_ref(&generation)
        )
        .is_err());
        assert!(generation.is_dir());
        assert!(cache.is_dir());
    }
    use tempfile::TempDir;

    #[cfg(unix)]
    #[test]
    fn runtime_markers_never_follow_links_left_by_builds() {
        let root = TempDir::new().unwrap();
        let staging = root.path().join("staging");
        fs::create_dir(&staging).unwrap();
        let manager_file = root.path().join("manager-state");
        fs::write(&manager_file, "owned fixture state").unwrap();
        let marker = staging.join(READY_MARKER);
        std::os::unix::fs::symlink(&manager_file, &marker).unwrap();

        assert!(read_runtime_marker(&marker).is_err());
        write_runtime_marker(&marker, "ready").unwrap();
        assert_eq!(read_runtime_marker(&marker).unwrap(), "ready");
        assert_eq!(
            fs::read_to_string(manager_file).unwrap(),
            "owned fixture state"
        );
    }

    #[test]
    fn purge_pack_runtime_environments_removes_only_owned_paths() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("runtime_envs");
        let pack_path = root.join("removed_pack").join("python");
        let content_addressed_path = root.join("sha256").join("a".repeat(64));
        let retained_path = root.join("other_pack").join("python");
        std::fs::create_dir_all(&pack_path).unwrap();
        std::fs::create_dir_all(&content_addressed_path).unwrap();
        std::fs::create_dir_all(&retained_path).unwrap();
        std::fs::write(content_addressed_path.join(PACK_REF_MARKER), "removed_pack").unwrap();

        let removed = purge_pack_runtime_environments(&root, "removed_pack", &[]).unwrap();

        assert_eq!(removed, 2);
        assert!(!root.join("removed_pack").exists());
        assert!(!content_addressed_path.exists());
        assert!(retained_path.exists());
    }

    #[test]
    fn purge_pack_runtime_environments_rejects_paths_outside_root_before_deleting() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("runtime_envs");
        let pack_path = root.join("removed_pack").join("python");
        let outside_path = temp.path().join("outside");
        std::fs::create_dir_all(&pack_path).unwrap();
        std::fs::create_dir_all(&outside_path).unwrap();

        let error = purge_pack_runtime_environments(
            &root,
            "removed_pack",
            std::slice::from_ref(&outside_path),
        )
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("outside the runtime environment root"));
        assert!(pack_path.exists());
        assert!(outside_path.exists());
    }

    #[test]
    fn purge_pack_runtime_environments_rejects_recorded_namespace_roots() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("runtime_envs");
        let pack_path = root.join("removed_pack").join("python");
        let cache_root = root.join("sha256");
        std::fs::create_dir_all(&pack_path).unwrap();
        std::fs::create_dir_all(cache_root.join("cached-environment")).unwrap();

        let error = purge_pack_runtime_environments(
            &root,
            "removed_pack",
            std::slice::from_ref(&cache_root),
        )
        .unwrap_err();

        assert!(error.to_string().contains("too broad to purge"));
        assert!(pack_path.exists());
        assert!(cache_root.exists());
    }

    #[test]
    fn pack_runtime_environment_paths_are_serialized_relative_to_the_root() {
        let root = PathBuf::from("/opt/attune/runtime_envs");
        let paths = vec![
            root.join("sha256").join("a".repeat(64)),
            root.join("example").join("python-3.12"),
        ];

        let relative = pack_runtime_environment_relative_paths(&root, &paths).unwrap();

        assert_eq!(
            relative,
            vec![
                PathBuf::from("sha256").join("a".repeat(64)),
                PathBuf::from("example").join("python-3.12"),
            ]
        );
    }

    #[test]
    fn staged_runtime_environment_removal_restores_on_drop() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("runtime_envs");
        let pack_path = root.join("removed_pack").join("python");
        std::fs::create_dir_all(&pack_path).unwrap();

        let removal = stage_pack_runtime_environment_removal(&root, "removed_pack", &[]).unwrap();
        assert!(!root.join("removed_pack").exists());

        drop(removal);

        assert!(pack_path.exists());
    }

    #[test]
    fn pack_removal_excludes_legacy_readers_and_writers_until_rollback() {
        use crate::runtime_paths::{try_read_runtime_environment, try_write_runtime_environment};

        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let environment = root.join("example/python");
        fs::create_dir_all(&environment).unwrap();

        let reader = try_read_runtime_environment(root, &environment)
            .unwrap()
            .unwrap();
        let error = stage_pack_runtime_environment_removal(root, "example", &[])
            .err()
            .expect("a descendant reader prevents staging");
        assert!(
            matches!(error, Error::InvalidState(ref message) if message.contains("namespace is in use"))
        );
        drop(reader);

        let writer = try_write_runtime_environment(root, &environment)
            .unwrap()
            .unwrap();
        let error = purge_pack_runtime_environments(root, "example", &[]).unwrap_err();
        assert!(
            matches!(error, Error::InvalidState(ref message) if message.contains("namespace is in use"))
        );
        drop(writer);

        let removal = stage_pack_runtime_environment_removal(root, "example", &[]).unwrap();
        assert!(!environment.exists());
        assert!(try_read_runtime_environment(root, &environment)
            .unwrap()
            .is_none());
        assert!(try_write_runtime_environment(root, &environment)
            .unwrap()
            .is_none());
        drop(removal);
        assert!(environment.is_dir());
        assert!(try_write_runtime_environment(root, &environment)
            .unwrap()
            .is_some());
    }

    #[test]
    fn staged_runtime_environment_removal_deletes_backups_after_commit() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("runtime_envs");
        let pack_path = root.join("removed_pack").join("python");
        std::fs::create_dir_all(&pack_path).unwrap();

        let mut removal =
            stage_pack_runtime_environment_removal(&root, "removed_pack", &[]).unwrap();
        assert_eq!(removal.finalize_after_commit().unwrap(), 1);
        drop(removal);

        assert!(!root.join("removed_pack").exists());
        let remaining: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(remaining, [".legacy-setup"]);
    }

    #[test]
    fn cache_key_changes_for_every_correctness_input() {
        let digest = "a".repeat(64);
        let dependency = "b".repeat(64);
        let base =
            RuntimeCacheKey::new(&digest, &dependency, "python", "3.12", "worker-v1").unwrap();
        for changed in [
            RuntimeCacheKey::new(&"c".repeat(64), &dependency, "python", "3.12", "worker-v1")
                .unwrap(),
            RuntimeCacheKey::new(&digest, &"c".repeat(64), "python", "3.12", "worker-v1").unwrap(),
            RuntimeCacheKey::new(&digest, &dependency, "node", "3.12", "worker-v1").unwrap(),
            RuntimeCacheKey::new(&digest, &dependency, "python", "3.13", "worker-v1").unwrap(),
            RuntimeCacheKey::new(&digest, &dependency, "python", "3.12", "worker-v2").unwrap(),
        ] {
            assert_ne!(base, changed);
        }
    }

    #[test]
    fn sensor_cache_key_changes_with_setup_configuration() {
        use crate::models::runtime::{DependencyConfig, RuntimeExecutionConfig};
        let mut config = RuntimeExecutionConfig {
            dependencies: Some(DependencyConfig {
                manifest_file: "requirements.txt".into(),
                install_command: vec!["pip".into(), "install".into()],
            }),
            ..Default::default()
        };
        let key = |config: &RuntimeExecutionConfig| {
            RuntimeCacheKey::for_sensor(
                &"a".repeat(64),
                &"b".repeat(64),
                "python",
                "3.12",
                "worker-v1",
                config,
            )
            .unwrap()
        };
        let original = key(&config);
        assert_eq!(original, key(&config.clone()));
        config
            .dependencies
            .as_mut()
            .unwrap()
            .install_command
            .push("--no-cache-dir".into());
        assert_ne!(original, key(&config));
    }

    #[cfg(unix)]
    #[test]
    fn broken_digest_discovery_does_not_block_unrelated_pack_cleanup() {
        let root = TempDir::new().unwrap();
        let cache = TempDir::new().unwrap();
        let entry = cache.path().join("a".repeat(64));
        fs::create_dir(&entry).unwrap();
        write_runtime_cache_owner(&entry, "example").unwrap();
        std::os::unix::fs::symlink(cache.path(), root.path().join("sha256")).unwrap();
        let legacy = root.path().join("example").join("python");
        fs::create_dir_all(&legacy).unwrap();

        let recorded = root.path().join("sha256").join("a".repeat(64));
        assert!(purge_pack_runtime_environments(root.path(), "example", &[recorded]).is_err());
        assert!(legacy.is_dir());
        assert_eq!(
            purge_pack_runtime_environments(root.path(), "example", &[]).unwrap(),
            1
        );
        assert!(!legacy.exists());
        assert!(entry.is_dir());
    }

    #[test]
    fn only_matching_ready_marker_publishes_a_cache_hit() {
        let temp = tempfile::tempdir().unwrap();
        let key = RuntimeCacheKey::new(
            &"a".repeat(64),
            &"b".repeat(64),
            "python",
            "3.12",
            "worker-v1",
        )
        .unwrap();
        assert!(!key.is_ready(temp.path()));
        key.write_ready_marker(temp.path()).unwrap();
        assert!(key.is_ready(temp.path()));
    }

    #[test]
    fn empty_dir_and_pod_rwo_roots_share_atomic_publication_rules() {
        for volume_kind in ["empty-dir", "pod-rwo"] {
            let root = tempfile::tempdir().unwrap();
            let base = root.path().join(volume_kind);
            let key = RuntimeCacheKey::new(
                &"a".repeat(64),
                &"b".repeat(64),
                "python",
                "3.12",
                "worker-v1",
            )
            .unwrap();
            let destination = key.path(&base);
            std::fs::create_dir_all(destination.parent().unwrap()).unwrap();

            let interrupted = key.temporary_sibling(&destination).unwrap();
            std::fs::create_dir(&interrupted).unwrap();
            std::fs::write(interrupted.join("partial"), b"partial").unwrap();
            assert!(key.publish(&interrupted, &destination).is_err());
            assert!(!destination.exists());

            let temporary = key.temporary_sibling(&destination).unwrap();
            std::fs::create_dir(&temporary).unwrap();
            std::fs::write(temporary.join("complete"), b"complete").unwrap();
            key.write_ready_marker(&temporary).unwrap();
            key.publish(&temporary, &destination).unwrap();
            assert_eq!(
                std::fs::read(destination.join("complete")).unwrap(),
                b"complete"
            );
        }
    }
}
