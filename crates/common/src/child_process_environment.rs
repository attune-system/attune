//! Explicit parent-variable selection for pack-controlled subprocesses.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::process::Command;

const BASE_VARIABLES: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "TZ",
    "TMPDIR",
    "LC_ALL",
    "LC_CTYPE",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_COLLATE",
    "LC_MONETARY",
    "LC_MESSAGES",
    "LC_PAPER",
    "LC_NAME",
    "LC_ADDRESS",
    "LC_TELEPHONE",
    "LC_MEASUREMENT",
    "LC_IDENTIFICATION",
];

#[cfg(windows)]
const WINDOWS_BASE_VARIABLES: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "WINDIR",
    "PATHEXT",
    "USERPROFILE",
    "TEMP",
    "TMP",
];

#[derive(Clone)]
pub struct ChildProcessEnvironment {
    values: BTreeMap<OsString, OsString>,
    runtime_recipe_digests: BTreeSet<String>,
    legacy_runtime_digests: BTreeSet<String>,
    workload_sandbox: crate::workload_sandbox::WorkloadSandbox,
    preparation_revision: Option<String>,
    object_backed_preparation: bool,
    offline_preparation: bool,
}

impl fmt::Debug for ChildProcessEnvironment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChildProcessEnvironment")
            .field("variable_names", &self.values.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Default for ChildProcessEnvironment {
    fn default() -> Self {
        Self::capture(&[]).expect("the default child environment has no invalid passthrough names")
    }
}

fn read_digests(parent: &[(OsString, OsString)], name: &str) -> crate::Result<BTreeSet<String>> {
    let Some((_, value)) = parent.iter().find(|(key, _)| key == name) else {
        return Ok(BTreeSet::new());
    };
    let value = value
        .to_str()
        .ok_or_else(|| crate::Error::validation(format!("{name} must be UTF-8")))?;
    let digests = value
        .split(',')
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    if digests.iter().any(|digest| {
        digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }) {
        return Err(crate::Error::validation(format!(
            "{name} requires lowercase SHA-256 digests"
        )));
    }
    Ok(digests)
}

impl ChildProcessEnvironment {
    pub async fn capture_for_service(
        passthrough: &[String],
        api_artifacts: bool,
    ) -> crate::Result<Self> {
        let environment = Self::capture(passthrough)?;
        let sandbox = crate::workload_sandbox::WorkloadSandbox::from_environment(api_artifacts)
            .await
            .map_err(|error| crate::Error::validation(error.to_string()))?;
        Ok(environment.with_workload_sandbox(sandbox))
    }

    pub fn capture(passthrough: &[String]) -> crate::Result<Self> {
        Self::from_parent(std::env::vars_os(), passthrough)
    }

    pub fn from_parent(
        parent: impl IntoIterator<Item = (OsString, OsString)>,
        passthrough: &[String],
    ) -> crate::Result<Self> {
        validate_passthrough_env(passthrough)?;
        let parent: Vec<_> = parent.into_iter().collect();
        let preparation_revision = parent
            .iter()
            .find(|(name, _)| name == "ATTUNE_RUNTIME_PREPARATION_REVISION")
            .map(|(_, value)| {
                value
                    .to_str()
                    .filter(|value| {
                        !value.is_empty()
                            && value.len() <= 128
                            && value
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
                    })
                    .map(str::to_owned)
                    .ok_or_else(|| crate::Error::validation("Invalid runtime preparation revision"))
            })
            .transpose()?;
        let runtime_recipe_digests = read_digests(&parent, "ATTUNE_RUNTIME_RECIPE_DIGESTS")?;
        let legacy_runtime_digests = read_digests(&parent, "ATTUNE_LEGACY_RUNTIME_DIGESTS")?;
        let mut names: BTreeSet<&str> = BASE_VARIABLES.iter().copied().collect();
        names.extend(passthrough.iter().map(String::as_str));
        #[cfg(windows)]
        names.extend(WINDOWS_BASE_VARIABLES.iter().copied());
        let values = parent
            .into_iter()
            .filter(|(key, _)| {
                key.to_str().is_some_and(|key| {
                    #[cfg(windows)]
                    {
                        names.iter().any(|name| name.eq_ignore_ascii_case(key))
                    }
                    #[cfg(not(windows))]
                    {
                        names.contains(key)
                    }
                })
            })
            .collect();
        Ok(Self {
            values,
            runtime_recipe_digests,
            legacy_runtime_digests,
            workload_sandbox: Default::default(),
            preparation_revision,
            object_backed_preparation: false,
            offline_preparation: false,
        })
    }

    /// Clear inheritance before applying the selected baseline and explicit overlays.
    pub fn apply(&self, command: &mut Command) {
        command.env_clear().envs(&self.values);
    }

    /// Operator policy captured at startup, never inherited by workload children.
    pub fn admits_runtime_recipe(&self, digest: &str) -> bool {
        self.runtime_recipe_digests.contains(digest)
    }

    pub(crate) fn admits_legacy_runtime(&self, digest: &str) -> bool {
        self.legacy_runtime_digests.contains(digest)
    }

    pub fn runtime_recipe_digests(&self) -> impl Iterator<Item = &str> {
        self.runtime_recipe_digests.iter().map(String::as_str)
    }

    pub fn uses_workload_sandbox(&self) -> bool {
        matches!(
            self.workload_sandbox,
            crate::workload_sandbox::WorkloadSandbox::Bubblewrap
        )
    }

    pub(crate) fn preparation_revision(&self) -> Option<&str> {
        self.preparation_revision
            .as_deref()
            .filter(|_| self.uses_workload_sandbox())
    }

    pub fn with_preparation_storage(mut self, storage: &crate::config::BlobStorageConfig) -> Self {
        self.object_backed_preparation =
            !matches!(storage, crate::config::BlobStorageConfig::Filesystem { .. });
        self
    }

    pub fn with_object_preparation(mut self, object_backed: bool) -> Self {
        self.object_backed_preparation = object_backed;
        self
    }

    pub(crate) fn object_backed_preparation(&self) -> bool {
        self.object_backed_preparation
    }

    pub(crate) fn for_install_preparation(&self) -> Self {
        let mut environment = self.clone();
        environment.values = BTreeMap::from([
            ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
            ("LANG".into(), "C.UTF-8".into()),
            ("TZ".into(), "UTC".into()),
        ]);
        environment.offline_preparation = true;
        environment
    }

    /// Call before configuring process supervision. Writable paths must be owned
    /// by this build or invocation.
    pub(crate) fn sandbox_staged_workload(
        &self,
        command: Command,
        read_paths: &[&std::path::Path],
        write_paths: &[&std::path::Path],
        tools: &[(&std::path::Path, &std::path::Path)],
    ) -> std::io::Result<Command> {
        self.workload_sandbox.wrap_staged(
            command,
            read_paths,
            write_paths,
            tools,
            self.offline_preparation,
        )
    }

    /// Legacy environment builders can write to their staging tree and read the
    /// pack's files. Provision the destination before Bubblewrap binds it.
    pub fn sandbox_environment_setup(
        &self,
        mut command: Command,
        pack_dir: &std::path::Path,
        staging_dir: &std::path::Path,
    ) -> std::io::Result<Command> {
        if !self.uses_workload_sandbox() {
            return Ok(command);
        }
        let pack = pack_dir.canonicalize()?;
        std::fs::create_dir_all(staging_dir)?;
        let staging = staging_dir.canonicalize()?;
        if staging.starts_with(&pack) {
            return Err(std::io::Error::other(
                "Runtime staging must be outside the pack",
            ));
        }
        command.env("TMPDIR", "/tmp");
        self.sandbox_staged_workload(command, &[&pack], &[&staging], &[])
    }

    pub fn with_workload_sandbox(
        mut self,
        sandbox: crate::workload_sandbox::WorkloadSandbox,
    ) -> Self {
        self.workload_sandbox = sandbox;
        self
    }

    pub fn sandbox_workload(
        &self,
        command: Command,
        read_paths: &[&std::path::Path],
    ) -> std::io::Result<Command> {
        self.workload_sandbox.wrap(command, read_paths)
    }

    pub fn sandbox_workload_with_invocation_name(
        &self,
        command: Command,
        read_paths: &[&std::path::Path],
        invocation_name: Option<&str>,
    ) -> std::io::Result<Command> {
        self.workload_sandbox.wrap_with_invocation_name(
            command,
            read_paths,
            invocation_name.map(std::ffi::OsStr::new),
        )
    }

    pub fn sandbox_workload_observed(
        &self,
        command: Command,
        read_paths: &[&std::path::Path],
        invocation_name: Option<&str>,
        observe: bool,
    ) -> std::io::Result<(Command, Option<crate::workload_sandbox::WorkloadExit>)> {
        if observe {
            self.workload_sandbox.wrap_observed(
                command,
                read_paths,
                invocation_name.map(std::ffi::OsStr::new),
            )
        } else {
            Ok((
                self.sandbox_workload_with_invocation_name(command, read_paths, invocation_name)?,
                None,
            ))
        }
    }

    pub fn get(&self, name: &str) -> Option<&OsStr> {
        #[cfg(windows)]
        {
            self.values.iter().find_map(|(key, value)| {
                key.to_str()
                    .filter(|key| key.eq_ignore_ascii_case(name))
                    .map(|_| value.as_os_str())
            })
        }
        #[cfg(not(windows))]
        {
            self.values.get(OsStr::new(name)).map(OsString::as_os_str)
        }
    }
}

pub fn validate_passthrough_env(names: &[String]) -> crate::Result<()> {
    let mut seen = BTreeSet::new();
    for name in names {
        let mut bytes = name.bytes();
        let valid_start = bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_');
        if !valid_start || !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') {
            return Err(crate::Error::validation(format!(
                "Invalid passthrough environment name '{name}'; use an exact variable name, not a pattern"
            )));
        }
        if name.to_ascii_uppercase().starts_with("ATTUNE_") {
            return Err(crate::Error::validation(format!(
                "Passthrough environment name '{name}' is reserved; Attune context must be supplied by the service"
            )));
        }
        let comparison = if cfg!(windows) {
            name.to_ascii_uppercase()
        } else {
            name.clone()
        };
        if !seen.insert(comparison) {
            return Err(crate::Error::validation(format!(
                "Duplicate passthrough environment name '{name}'"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parent() -> Vec<(OsString, OsString)> {
        [
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/home/pack"),
            ("LANG", "C.UTF-8"),
            ("LC_ALL", "C"),
            ("LC_SECRET", "dummy-locale-secret"),
            ("ATTUNE__SECURITY__JWT_SECRET", "dummy-jwt-secret"),
            ("ATTUNE_API_TOKEN", "dummy-service-token"),
            ("AWS_SECRET_ACCESS_KEY", "dummy-storage-secret"),
            ("HTTP_PROXY", "dummy-proxy"),
            ("SSL_CERT_FILE", "/owned/ca.pem"),
            ("SERVICE_ONLY", "dummy-service-secret"),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect()
    }

    #[test]
    fn default_selection_excludes_credentials_and_ambient_runtime_settings() {
        let environment = ChildProcessEnvironment::from_parent(parent(), &[]).unwrap();
        assert_eq!(environment.get("PATH"), Some(OsStr::new("/usr/bin:/bin")));
        assert_eq!(environment.get("LC_ALL"), Some(OsStr::new("C")));
        for name in [
            "ATTUNE__SECURITY__JWT_SECRET",
            "ATTUNE_API_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "HTTP_PROXY",
            "SSL_CERT_FILE",
            "SERVICE_ONLY",
            "LC_SECRET",
        ] {
            assert!(
                environment.get(name).is_none(),
                "Unexpected selected variable {name}"
            );
        }
        let debug = format!("{environment:?}");
        assert!(!debug.contains("/home/pack"));
        assert!(!debug.contains("dummy"));
    }

    #[test]
    fn passthrough_is_exact_named_and_instance_local() {
        let environment = ChildProcessEnvironment::from_parent(
            parent(),
            &["HTTP_PROXY".into(), "SSL_CERT_FILE".into()],
        )
        .unwrap();
        assert_eq!(
            environment.get("HTTP_PROXY"),
            Some(OsStr::new("dummy-proxy"))
        );
        assert_eq!(
            environment.get("SSL_CERT_FILE"),
            Some(OsStr::new("/owned/ca.pem"))
        );
        let other = ChildProcessEnvironment::from_parent(parent(), &[]).unwrap();
        assert!(other.get("HTTP_PROXY").is_none());
        assert!(environment.get("SERVICE_ONLY").is_none());
    }

    #[test]
    fn invalid_passthrough_configuration_is_rejected() {
        for names in [
            vec![""],
            vec!["HTTP_*"],
            vec!["HTTP_PROXY=foo"],
            vec!["ATTUNE_API_TOKEN"],
            vec!["ATTUNE__DATABASE__URL"],
            vec!["HTTP_PROXY", "HTTP_PROXY"],
        ] {
            assert!(validate_passthrough_env(
                &names.into_iter().map(str::to_string).collect::<Vec<_>>()
            )
            .is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn selected_non_utf8_values_are_preserved() {
        use std::os::unix::ffi::OsStringExt;
        let value = OsString::from_vec(vec![b'/', 0xff]);
        let environment =
            ChildProcessEnvironment::from_parent([(OsString::from("HOME"), value.clone())], &[])
                .unwrap();
        assert_eq!(environment.get("HOME"), Some(value.as_os_str()));
        let mut command = Command::new("/bin/sh");
        environment.apply(&mut command);
        assert_eq!(
            command
                .get_envs()
                .find(|(key, _)| *key == "HOME")
                .and_then(|(_, value)| value),
            Some(value.as_os_str())
        );
    }
}
