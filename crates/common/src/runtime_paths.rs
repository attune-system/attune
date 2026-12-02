//! Filesystem boundaries for legacy runtime setup and launch.

use crate::{Error, Result};
use std::io::ErrorKind;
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
    let root = std::path::absolute(root).map_err(|error| Error::io(error.to_string()))?;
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
    let root = absolute_root(root)?;
    if destination
        .components()
        .any(|part| part == Component::ParentDir)
    {
        return Err(Error::validation(
            "Runtime environment path contains a parent component",
        ));
    }
    let destination =
        std::path::absolute(destination).map_err(|error| Error::io(error.to_string()))?;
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
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::io(error.to_string())),
    }
    if checked_path_exists(&root, &destination)? && !destination.is_dir() {
        return Err(Error::validation(
            "Runtime environment destination must be a directory",
        ));
    }
    Ok(())
}

fn absolute_root(root: &Path) -> Result<PathBuf> {
    // Collecting components removes a trailing separator without resolving
    // the final component, so a directory symlink stays visible to the check.
    Ok(std::path::absolute(root)
        .map_err(io_error)?
        .components()
        .collect())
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

    let root = absolute_root(root)?;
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
    #[cfg(target_os = "linux")]
    let file = {
        use rustix::fs::{openat, Mode, OFlags};
        let (directory, leaf) = open_parent_beneath(root, path, true)?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = openat(&directory, &leaf, flags, Mode::empty()).map_err(io_error)?;
        std::fs::File::from(fd)
    };
    #[cfg(not(target_os = "linux"))]
    let file = {
        let _ = root;
        std::fs::File::open(path).map_err(io_error)?
    };
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(Error::validation(
            "Runtime input must be a regular pack file",
        ));
    }
    Ok(file)
}

/// Remove a legacy environment, anchored to its checked parent on Linux.
pub fn remove_environment_directory(root: &Path, destination: &Path) -> Result<()> {
    validate_environment_path(root, destination)?;
    if !destination.exists() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let (directory, leaf) = open_parent_beneath(root, destination, false)?;
        let anchored = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())).join(leaf);
        std::fs::remove_dir_all(anchored).map_err(io_error)?;
    }
    #[cfg(not(target_os = "linux"))]
    std::fs::remove_dir_all(destination).map_err(io_error)?;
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
    let name = format!(".runtime.{}.tmp", uuid::Uuid::new_v4());
    let quarantine = destination.with_file_name(&name);
    #[cfg(target_os = "linux")]
    {
        let (directory, leaf) = open_parent_beneath(root, destination, false)?;
        rustix::fs::renameat(&directory, leaf, &directory, &name).map_err(io_error)?;
    }
    #[cfg(not(target_os = "linux"))]
    std::fs::rename(destination, &quarantine).map_err(io_error)?;
    Ok(Some(quarantine))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::runtime::{DependencyConfig, RuntimeExecutionConfig};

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
