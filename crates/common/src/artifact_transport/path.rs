use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};

/// A non-empty, unambiguous relative path below the artifact storage root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedRelativePath(String);

impl ValidatedRelativePath {
    pub fn new(value: &str) -> Result<Self> {
        if value.is_empty() {
            return Err(invalid_path("path must not be empty"));
        }
        if value.contains('\0') {
            return Err(invalid_path("NUL bytes are not allowed"));
        }
        if value.contains('\\') {
            return Err(invalid_path("backslashes are not allowed"));
        }
        // Colons can denote Windows drive prefixes or alternate data streams.
        if value.contains(':') {
            return Err(invalid_path("colons are not allowed"));
        }

        let path = Path::new(value); // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path -- This constructor parses the input so it can reject absolute, prefixed, parent, current-directory, and ambiguous components.
        if path.is_absolute() {
            return Err(invalid_path("absolute paths are not allowed"));
        }

        for component in path.components() {
            match component {
                Component::Normal(_) => {}
                Component::Prefix(_) | Component::RootDir => {
                    return Err(invalid_path("rooted or prefixed paths are not allowed"));
                }
                Component::ParentDir => {
                    return Err(invalid_path("parent path components are not allowed"));
                }
                Component::CurDir => {
                    return Err(invalid_path("current-directory components are not allowed"));
                }
            }
        }

        // Path::components normalizes repeated and trailing separators. Reject
        // them so API and filesystem transports always interpret the same path.
        if value.split('/').any(str::is_empty) {
            return Err(invalid_path("empty path components are not allowed"));
        }
        if value.split('/').any(|segment| segment == ".") {
            return Err(invalid_path("current-directory components are not allowed"));
        }

        Ok(Self(value.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }
}

fn invalid_path(reason: &str) -> Error {
    Error::Validation(format!("Invalid artifact relative path: {reason}"))
}

fn symlink_error(path: &Path) -> Error {
    Error::PermissionDenied(format!(
        "Artifact path contains a symbolic link: '{}'",
        path.display()
    ))
}

#[cfg(any(unix, windows))]
fn hard_link_error(path: &Path) -> Error {
    Error::PermissionDenied(format!(
        "Artifact path is a hard-linked regular file: '{}'",
        path.display()
    ))
}

/// Reject a regular file that has another hard link on Unix.
///
/// Artifact authorization is path-based, so allowing two paths to address the
/// same inode would let writes or deletes cross an authorization boundary.
pub fn reject_hard_linked_regular_file(path: &Path, metadata: &std::fs::Metadata) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        if metadata.is_file() && metadata.nlink() > 1 {
            return Err(hard_link_error(path));
        }
    }

    #[cfg(not(unix))]
    let _ = (path, metadata);

    Ok(())
}

/// Open a regular staged file without following links beneath the trusted root.
pub(super) async fn open_staged_file(
    root: PathBuf,
    relative: ValidatedRelativePath,
) -> Result<Option<tokio::fs::File>> {
    let file = tokio::task::spawn_blocking(move || {
        let path = root.join(relative.as_path());
        let file = match root
            .canonicalize()
            .and_then(|root| open_staged_file_beneath(&root, &relative))
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(Error::io(format!(
                    "Cannot open staged artifact '{}': {error}",
                    path.display()
                )))
            }
        };
        let metadata = file
            .metadata()
            .map_err(|error| Error::io(error.to_string()))?;
        if !metadata.is_file() {
            return Err(Error::validation("Staged artifact must be a regular file"));
        }
        reject_hard_linked_regular_file(&path, &metadata)?;
        #[cfg(windows)]
        reject_windows_staged_hard_link(&path, &file)?;
        Ok(Some(file))
    })
    .await
    .map_err(|error| Error::io(error.to_string()))??;
    Ok(file.map(tokio::fs::File::from_std))
}

#[cfg(windows)]
fn reject_windows_staged_hard_link(path: &Path, file: &std::fs::File) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    // Inspect the same handle that the staged upload will read.
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` owns a live handle and `info` is a writable record.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(Error::io(format!(
            "Cannot inspect staged artifact '{}': {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    if info.nNumberOfLinks > 1 {
        return Err(hard_link_error(path));
    }
    Ok(())
}

#[cfg(unix)]
fn open_staged_file_beneath(
    root: &Path,
    relative: &ValidatedRelativePath,
) -> std::io::Result<std::fs::File> {
    use rustix::fs::{open, openat, Mode, OFlags};

    let directory_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut directory = open(root, directory_flags, Mode::empty())?;
    let path = relative.as_path();
    for component in path.parent().expect("validated relative path").components() {
        directory = openat(
            &directory,
            component.as_os_str(),
            directory_flags,
            Mode::empty(),
        )?;
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = openat(
        directory,
        path.file_name().expect("validated relative path"),
        flags,
        Mode::empty(),
    )?;
    Ok(file.into())
}

#[cfg(windows)]
fn open_staged_file_beneath(
    root: &Path,
    relative: &ValidatedRelativePath,
) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let open = |path: &Path, directory: bool| {
        // Parent handles remain open without delete sharing, pinning the
        // pathname while the next component is opened and inspected.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | if directory { 0 } else { FILE_SHARE_WRITE })
            .custom_flags(
                FILE_FLAG_OPEN_REPARSE_POINT
                    | if directory {
                        FILE_FLAG_BACKUP_SEMANTICS
                    } else {
                        0
                    },
            )
            .open(path)?;
        let metadata = file.metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (directory && !metadata.is_dir())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Invalid staged artifact path component",
            ));
        }
        Ok(file)
    };
    let mut path = root.to_owned();
    let mut parents = vec![open(&path, true)?];
    for component in relative
        .as_path()
        .parent()
        .expect("validated relative path")
        .components()
    {
        path.push(component.as_os_str());
        parents.push(open(&path, true)?);
    }
    open(&root.join(relative.as_path()), false)
}

#[cfg(not(any(unix, windows)))]
fn open_staged_file_beneath(_: &Path, _: &ValidatedRelativePath) -> std::io::Result<std::fs::File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Secure staged files are unsupported on this platform",
    ))
}

/// Resolve a validated artifact path and reject every existing symlink component.
///
/// This prevents stable symlink escapes. A hostile process with write access to
/// the artifact directory could still replace a checked component before the
/// caller opens it; fully eliminating that race requires descriptor-relative OS
/// APIs not currently exposed by this transport abstraction.
pub async fn resolve_checked_path(
    base: &Path,
    relative: &ValidatedRelativePath,
) -> Result<PathBuf> {
    let canonical_base = tokio::fs::canonicalize(base).await.map_err(|e| {
        Error::Io(format!(
            "Failed to resolve artifact root '{}': {e}",
            base.display()
        ))
    })?;
    let mut current = canonical_base.clone();

    for component in relative.as_path().components() {
        current.push(component.as_os_str());
        match tokio::fs::symlink_metadata(&current).await {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(symlink_error(&current));
                }
                reject_hard_linked_regular_file(&current, &metadata)?;
                let canonical = tokio::fs::canonicalize(&current).await.map_err(|e| {
                    Error::Io(format!("Failed to resolve '{}': {e}", current.display()))
                })?;
                if !canonical.starts_with(&canonical_base) {
                    return Err(Error::PermissionDenied(format!(
                        "Artifact path escapes storage root: '{}'",
                        current.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(Error::Io(format!(
                    "Failed to inspect artifact path '{}': {e}",
                    current.display()
                )));
            }
        }
    }

    Ok(canonical_base.join(relative.as_path()))
}

/// Create a validated path's parents one component at a time, rejecting symlinks.
pub async fn ensure_checked_parent_dirs(
    base: &Path,
    relative: &ValidatedRelativePath,
) -> Result<PathBuf> {
    crate::utils::create_shared_dir_all(base)
        .await
        .map_err(|e| {
            Error::Io(format!(
                "Failed to create artifact root '{}': {e}",
                base.display()
            ))
        })?;
    let canonical_base = tokio::fs::canonicalize(base).await.map_err(|e| {
        Error::Io(format!(
            "Failed to resolve artifact root '{}': {e}",
            base.display()
        ))
    })?;
    let mut current = canonical_base.clone();

    if let Some(parent) = relative.as_path().parent() {
        for component in parent.components() {
            current.push(component.as_os_str());
            match tokio::fs::symlink_metadata(&current).await {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() {
                        return Err(symlink_error(&current));
                    }
                    if !metadata.is_dir() {
                        return Err(Error::Io(format!(
                            "Artifact parent '{}' is not a directory",
                            current.display()
                        )));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    match tokio::fs::create_dir(&current).await {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(e) => {
                            return Err(Error::Io(format!(
                                "Failed to create artifact directory '{}': {e}",
                                current.display()
                            )));
                        }
                    }
                    let metadata = tokio::fs::symlink_metadata(&current).await.map_err(|e| {
                        Error::Io(format!(
                            "Failed to inspect created artifact directory '{}': {e}",
                            current.display()
                        ))
                    })?;
                    if metadata.file_type().is_symlink() || !metadata.is_dir() {
                        return Err(symlink_error(&current));
                    }
                }
                Err(e) => {
                    return Err(Error::Io(format!(
                        "Failed to inspect artifact directory '{}': {e}",
                        current.display()
                    )));
                }
            }

            let canonical = tokio::fs::canonicalize(&current).await.map_err(|e| {
                Error::Io(format!("Failed to resolve '{}': {e}", current.display()))
            })?;
            if !canonical.starts_with(&canonical_base) {
                return Err(Error::PermissionDenied(format!(
                    "Artifact path escapes storage root: '{}'",
                    current.display()
                )));
            }
        }
    }

    let full_path = canonical_base.join(relative.as_path());
    if let Ok(metadata) = tokio::fs::symlink_metadata(&full_path).await {
        if metadata.file_type().is_symlink() {
            return Err(symlink_error(&full_path));
        }
        reject_hard_linked_regular_file(&full_path, &metadata)?;
    }
    Ok(full_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_component_aware_relative_paths() {
        assert!(ValidatedRelativePath::new("core/logs/v1.txt").is_ok());
        for invalid in [
            "",
            "/etc/passwd",
            "../escape",
            "a/../escape",
            "./file",
            "a/./file",
            "a//b",
            "a/",
            "C:/escape",
            "a\\..\\escape",
            "nul\0byte",
        ] {
            assert!(ValidatedRelativePath::new(invalid).is_err(), "{invalid}");
        }
        assert!(ValidatedRelativePath::new("not..a-parent/file").is_ok());
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn staged_file_requires_a_single_hard_link() {
        let root = tempfile::tempdir().unwrap();
        let staged = root.path().join("staged.txt");
        std::fs::write(&staged, b"fixture").unwrap();
        let open = || {
            open_staged_file(
                root.path().to_owned(),
                ValidatedRelativePath::new("staged.txt").unwrap(),
            )
        };
        let single = open().await.unwrap().unwrap();
        drop(single);

        std::fs::hard_link(staged, root.path().join("second-name.txt")).unwrap();
        assert!(matches!(open().await, Err(Error::PermissionDenied(_))));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_file_beneath_a_linked_root_keeps_the_selected_file_after_a_rename() {
        use tokio::io::AsyncReadExt;

        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("storage");
        std::fs::create_dir(&storage).unwrap();
        let alias = root.path().join("artifacts");
        std::os::unix::fs::symlink(&storage, &alias).unwrap();
        let path = storage.join("staged.txt");
        std::fs::write(&path, b"original").unwrap();
        let mut file = open_staged_file(alias, ValidatedRelativePath::new("staged.txt").unwrap())
            .await
            .unwrap()
            .unwrap();
        std::fs::rename(&path, storage.join("previous.txt")).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"original");
    }
}
