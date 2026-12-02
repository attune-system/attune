//! Runtime Detection Module
//!
//! Provides unified runtime capability detection for both sensor and worker services.
//! Supports three-tier configuration:
//! 1. Environment variable override (highest priority)
//! 2. Config file specification (medium priority)
//! 3. Database-driven detection with verification (lowest priority)
//!
//! Also provides alias-based matching functions ([`runtime_aliases_match_filter`]
//! and [`runtime_aliases_contain`]) for comparing runtime alias lists against
//! worker filters and capability strings. Aliases are declared per-runtime in
//! pack manifests, so no hardcoded alias table is needed here.

use crate::child_process_environment::ChildProcessEnvironment;
use crate::config::Config;
use crate::error::Result;
use crate::models::Runtime;
use crate::repositories::runtime::RuntimeRepository;
use crate::repositories::List;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::process::Command;
use tracing::{debug, info, warn};

mod version_probe;
pub use version_probe::{admit_legacy_version_probe, verify_registered_runtime_version};

fn platform_runtime_definition(
    reference: &str,
    version: Option<&str>,
) -> Option<&'static serde_json::Value> {
    use crate::platform_catalog::{definitions, ManagedComponentKind};
    use std::sync::LazyLock;

    static PLATFORM_RUNTIMES: LazyLock<Vec<serde_json::Value>> = LazyLock::new(|| {
        definitions()
            .expect("valid built-in platform catalog")
            .into_iter()
            .filter_map(|(kind, value)| (kind == ManagedComponentKind::Runtime).then_some(value))
            .collect()
    });
    let runtime = PLATFORM_RUNTIMES
        .iter()
        .find(|runtime| runtime["ref"] == reference)?;
    match version {
        Some(version) => runtime["versions"]
            .as_array()?
            .iter()
            .find(|candidate| candidate["version"] == version),
        None => Some(runtime),
    }
}

fn admit_legacy_probe(
    reference: &str,
    version: Option<&str>,
    commands: Option<&serde_json::Value>,
    interpreter: Option<&str>,
    environment: &ChildProcessEnvironment,
) -> bool {
    if let Some(commands) = commands {
        if platform_runtime_definition(reference, version)
            .and_then(|value| value.pointer("/distributions/verification/commands"))
            == Some(commands)
        {
            return true;
        }
    }
    let definition = json!({
        "runtime_ref": reference, "version": version, "commands": commands, "interpreter": interpreter,
    });
    operator_admits_legacy_definition(&definition, environment)
}

/// Starting a sensor is a separate authorization from checking tool availability.
/// Bind legacy launch and setup to the selected executable configuration.
pub fn require_legacy_sensor_runtime(
    reference: &str,
    version: Option<&str>,
    config: &crate::models::runtime::RuntimeExecutionConfig,
    is_native: bool,
    environment: &ChildProcessEnvironment,
) -> Result<()> {
    if is_native
        && config
            .environment
            .as_ref()
            .is_none_or(|environment| environment.env_type == "none")
        && config.dependencies.is_none()
        && config.env_vars.is_empty()
    {
        return Ok(());
    }

    let execution_config = serde_json::to_value(config)?;
    let platform_config = platform_runtime_definition(reference, version).and_then(|definition| {
        let mut platform_config: crate::models::runtime::RuntimeExecutionConfig =
            serde_json::from_value(definition.get("execution_config")?.clone()).ok()?;
        // Sensor version selection can use the generic Node executable after
        // local verification. Keep the rest of the canonical launch config exact.
        if reference == "core.nodejs"
            && version.is_some()
            && config.interpreter.binary == "node"
            && definition
                .pointer("/distributions/verification/commands")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|commands| commands.iter().any(|command| command["binary"] == "node"))
        {
            platform_config
                .interpreter
                .binary
                .clone_from(&config.interpreter.binary);
        }
        serde_json::to_value(platform_config).ok()
    });
    if platform_config.as_ref() == Some(&execution_config) {
        return Ok(());
    }

    let definition = json!({
        "runtime_ref": reference, "version": version, "sensor_execution_config": execution_config,
    });
    if !operator_admits_legacy_definition(&definition, environment) {
        return Err(crate::Error::PermissionDenied(
            "Legacy sensor runtime lacks operator admission".into(),
        ));
    }
    Ok(())
}

fn operator_admits_legacy_definition(
    definition: &serde_json::Value,
    environment: &ChildProcessEnvironment,
) -> bool {
    let Ok(bytes) = serde_jcs::to_vec(definition) else {
        return false;
    };
    let digest = crate::runtime_cache::sha256_bytes(&bytes);
    if environment.admits_legacy_runtime(&digest) {
        return true;
    }
    debug!(
        reference = %definition["runtime_ref"],
        version = %definition["version"],
        %digest,
        "Legacy runtime definition lacks operator admission"
    );
    false
}

/// Probe the API's current definitions locally. The catalog cannot grant
/// admission to run a recipe or choose which names the operator enabled.
pub async fn probe_manager_catalog(
    catalog: &crate::manager_control::ManagerRuntimeCatalog,
    sequence: i64,
    environment: &ChildProcessEnvironment,
    runtime_root: &std::path::Path,
    filter: Option<&[String]>,
    pack_jobs_only: bool,
) -> Result<crate::manager_control::ManagerRuntimeReport> {
    use crate::{
        manager_control::{ManagerRuntimeReport, RuntimeProbe},
        runtime_lifecycle::PreparationScope,
    };

    let mut runtimes = std::collections::BTreeMap::new();
    for runtime in &catalog.runtimes {
        if filter.is_some_and(|filter| {
            !runtime_aliases_match_filter(&runtime.aliases, filter)
                && !runtime_aliases_match_filter(std::slice::from_ref(&runtime.name), filter)
        }) {
            continue;
        }
        let mut probe = RuntimeProbe {
            default_available: false,
            recipe_digest: None,
            primary_version: None,
            versions: Default::default(),
        };
        if runtime.execution_config.get("lifecycle").is_some() {
            let Some(recipe) = runtime.parsed_execution_config().lifecycle else {
                continue;
            };
            let Ok(digest) = recipe.require_admission(environment) else {
                continue;
            };
            probe.recipe_digest = Some(digest);
            if let Ok(tools) = recipe.discover(environment).await {
                probe.primary_version = recipe
                    .tools
                    .iter()
                    .find(|tool| tool.primary)
                    .and_then(|tool| tools.get(&tool.name))
                    .map(|tool| tool.version.clone());
                probe.default_available = probe.primary_version.is_some();
            }
        } else {
            probe.default_available =
                RuntimeDetector::verify_definition(runtime, environment).await;
        }
        for version in catalog
            .versions
            .iter()
            .filter(|version| version.runtime == runtime.id)
        {
            if crate::runtime_lifecycle::validate_version_mode(
                &runtime.execution_config,
                &version.execution_config,
            )
            .is_ok()
                && verify_registered_runtime_version(version, environment).await
            {
                probe.versions.insert(version.id);
            }
        }
        if probe.default_available || !probe.versions.is_empty() {
            runtimes.insert(runtime.id, probe);
        }
    }
    let preparation_scope = PreparationScope::open(
        runtime_root,
        &environment
            .clone()
            .with_object_preparation(catalog.object_preparation),
    )
    .map_err(|error| crate::Error::validation(error.to_string()))?;
    Ok(ManagerRuntimeReport {
        revision: catalog.revision,
        sequence,
        runtimes,
        recipe_digests: environment
            .runtime_recipe_digests()
            .map(str::to_owned)
            .collect(),
        preparation_scope,
        runtime_filter: filter.map(<[String]>::to_vec),
        pack_jobs_only,
    })
}

/// Check if a runtime's aliases overlap with a filter list.
///
/// The filter list comes from `ATTUNE_WORKER_RUNTIMES` (e.g., `["python", "shell"]`).
/// A runtime matches if any of its declared aliases appear in the filter list.
/// Comparison is case-insensitive.
pub fn normalize_runtime_name(name: &str) -> String {
    match name.trim().to_ascii_lowercase().as_str() {
        "node" | "nodejs" | "node.js" => "node".to_string(),
        "python" | "python3" => "python".to_string(),
        "shell" | "bash" | "sh" => "shell".to_string(),
        "native" | "builtin" | "standalone" => "native".to_string(),
        "ruby" | "rb" => "ruby".to_string(),
        "go" | "golang" => "go".to_string(),
        "java" | "jdk" | "openjdk" => "java".to_string(),
        "perl" | "perl5" => "perl".to_string(),
        "r" | "rscript" => "r".to_string(),
        other => other.to_string(),
    }
}

pub fn runtime_aliases_match_filter(aliases: &[String], filter: &[String]) -> bool {
    aliases.iter().any(|alias| {
        let normalized_alias = normalize_runtime_name(alias);
        filter
            .iter()
            .any(|f| normalize_runtime_name(f) == normalized_alias)
    })
}

/// Check if a runtime's aliases contain a specific name.
///
/// Used by the scheduler to check if a worker's capability string
/// (e.g., "python") matches a runtime's aliases (e.g., ["python", "python3"]).
/// Comparison is case-insensitive.
pub fn runtime_aliases_contain(aliases: &[String], name: &str) -> bool {
    let normalized_name = normalize_runtime_name(name);
    aliases
        .iter()
        .any(|a| normalize_runtime_name(a) == normalized_name)
}

/// Runtime detection service
pub struct RuntimeDetector {
    pool: PgPool,
    child_environment: ChildProcessEnvironment,
}

impl RuntimeDetector {
    /// Create a new runtime detector
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            child_environment: Default::default(),
        }
    }

    pub fn with_child_environment(mut self, environment: ChildProcessEnvironment) -> Self {
        self.child_environment = environment;
        self
    }

    /// Detect available runtimes using three-tier priority:
    /// 1. Environment variable (ATTUNE_WORKER_RUNTIMES or ATTUNE_SENSOR_RUNTIMES)
    /// 2. Config file capabilities
    /// 3. Database-driven detection with verification
    ///
    /// Returns a HashMap of capabilities including the "runtimes" key with detected runtime names
    pub async fn detect_capabilities(
        &self,
        _config: &Config,
        env_var_name: &str,
        config_capabilities: Option<&HashMap<String, serde_json::Value>>,
    ) -> Result<HashMap<String, serde_json::Value>> {
        let mut capabilities = HashMap::new();

        // Check environment variable override first (highest priority)
        if let Ok(runtimes_env) = std::env::var(env_var_name) {
            info!(
                "Using runtimes from {} (override): {}",
                env_var_name, runtimes_env
            );
            let runtime_list: Vec<String> = runtimes_env
                .split(',')
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            capabilities.insert("runtimes".to_string(), json!(runtime_list));

            // Copy any other capabilities from config
            if let Some(config_caps) = config_capabilities {
                for (key, value) in config_caps.iter() {
                    if key != "runtimes" {
                        capabilities.insert(key.clone(), value.clone());
                    }
                }
            }

            return Ok(capabilities);
        }

        // Check config file (medium priority)
        if let Some(config_caps) = config_capabilities {
            if let Some(config_runtimes) = config_caps.get("runtimes") {
                if let Some(runtime_array) = config_runtimes.as_array() {
                    if !runtime_array.is_empty() {
                        info!("Using runtimes from config file");
                        let runtime_list: Vec<String> = runtime_array
                            .iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_lowercase()))
                            .collect();
                        capabilities.insert("runtimes".to_string(), json!(runtime_list));

                        // Copy other capabilities from config
                        for (key, value) in config_caps.iter() {
                            if key != "runtimes" {
                                capabilities.insert(key.clone(), value.clone());
                            }
                        }

                        return Ok(capabilities);
                    }
                }
            }

            // Copy non-runtime capabilities from config
            for (key, value) in config_caps.iter() {
                if key != "runtimes" {
                    capabilities.insert(key.clone(), value.clone());
                }
            }
        }

        // Database-driven detection (lowest priority)
        info!("No runtime override found, detecting from database...");
        let detected_runtimes = self.detect_from_database().await?;
        capabilities.insert("runtimes".to_string(), json!(detected_runtimes));

        Ok(capabilities)
    }

    /// Detect available runtimes by querying database and verifying each runtime
    pub async fn detect_from_database(&self) -> Result<Vec<String>> {
        info!("Querying database for runtime definitions...");

        // Query all runtimes from database
        let runtimes = RuntimeRepository::list(&self.pool).await?;

        info!("Found {} runtime(s) in database", runtimes.len());

        let mut available_runtimes = Vec::new();

        // Verify each runtime
        for runtime in runtimes {
            if self.verify_runtime_available(&runtime).await {
                info!("✓ Runtime available: {} ({})", runtime.name, runtime.r#ref);
                available_runtimes.push(runtime.name.to_lowercase());
            } else {
                debug!(
                    "✗ Runtime not available: {} ({})",
                    runtime.name, runtime.r#ref
                );
            }
        }

        info!("Detected available runtimes: {:?}", available_runtimes);

        Ok(available_runtimes)
    }

    /// Verify if a runtime is available on this system
    pub async fn verify_runtime_available(&self, runtime: &Runtime) -> bool {
        Self::verify_definition(runtime, &self.child_environment).await
    }

    pub async fn verify_definition(
        runtime: &Runtime,
        environment: &ChildProcessEnvironment,
    ) -> bool {
        if runtime.execution_config.get("lifecycle").is_some() {
            return match serde_json::from_value::<crate::models::runtime::RuntimeExecutionConfig>(
                runtime.execution_config.clone(),
            ) {
                Ok(config) => match config.lifecycle {
                    Some(recipe) => recipe.discover(environment).await.is_ok(),
                    None => false,
                },
                Err(_) => false,
            };
        }
        // Check if runtime is always available (e.g., shell, native)
        if let Some(verification) = runtime.distributions.get("verification") {
            if let Some(always_available) = verification.get("always_available") {
                if always_available.as_bool() == Some(true) {
                    debug!("Runtime {} is marked as always available", runtime.name);
                    return true;
                }
            }

            if let Some(check_required) = verification.get("check_required") {
                if check_required.as_bool() == Some(false) {
                    debug!(
                        "Runtime {} does not require verification check",
                        runtime.name
                    );
                    return true;
                }
            }

            // Get verification commands
            if let Some(commands) = verification.get("commands") {
                if let Some(commands_array) = commands.as_array() {
                    if commands_array.is_empty()
                        || !admit_legacy_probe(
                            &runtime.r#ref,
                            None,
                            Some(commands),
                            None,
                            environment,
                        )
                    {
                        return false;
                    }
                    // Try each command in priority order
                    let mut sorted_commands = commands_array.clone();
                    sorted_commands.sort_by_key(|cmd| {
                        cmd.get("priority").and_then(|p| p.as_i64()).unwrap_or(999)
                    });

                    for cmd in sorted_commands {
                        if Self::try_verification_command(&cmd, &runtime.name, environment).await {
                            return true;
                        }
                    }
                }
            }
        }

        // No verification metadata or all checks failed
        false
    }

    /// Exact recipe identities supplement name-based placement. An operator name
    /// filter narrows admission; it can never grant permission to execute a probe.
    pub async fn enrich_recipe_capabilities(
        &self,
        capabilities: &mut HashMap<String, serde_json::Value>,
        filter: Option<&[String]>,
    ) -> Result<()> {
        capabilities.insert(
            "runtime_recipe_digests".into(),
            json!(self
                .child_environment
                .runtime_recipe_digests()
                .collect::<Vec<_>>()),
        );
        let mut instances = serde_json::Map::new();
        let registered_versions =
            crate::repositories::runtime_version::RuntimeVersionRepository::list(&self.pool)
                .await?;
        for runtime in RuntimeRepository::list(&self.pool).await? {
            if filter.is_some_and(|filter| {
                !runtime_aliases_match_filter(&runtime.aliases, filter)
                    && !runtime_aliases_match_filter(std::slice::from_ref(&runtime.name), filter)
            }) {
                continue;
            }
            let Some(raw) = runtime.execution_config.get("lifecycle") else {
                continue;
            };
            let Ok(recipe) =
                serde_json::from_value::<crate::runtime_lifecycle::RuntimeRecipe>(raw.clone())
            else {
                continue;
            };
            let Ok(digest) = recipe.require_admission(&self.child_environment) else {
                continue;
            };
            let tools = recipe.discover(&self.child_environment).await.ok();
            let mut versions = Vec::new();
            let has_versions = registered_versions
                .iter()
                .any(|version| version.runtime == runtime.id);
            if !has_versions {
                if let Some(primary) = recipe
                    .tools
                    .iter()
                    .find(|tool| tool.primary)
                    .and_then(|tool| tools.as_ref()?.get(&tool.name))
                {
                    versions.push(json!(primary.version));
                }
            }
            for version in registered_versions
                .iter()
                .filter(|version| version.runtime == runtime.id)
            {
                if crate::runtime_lifecycle::validate_version_mode(
                    &runtime.execution_config,
                    &version.execution_config,
                )
                .is_ok()
                    && crate::runtime_lifecycle::verify_registered_version(
                        version,
                        &self.child_environment,
                    )
                    .await
                {
                    versions.push(json!(version.version));
                }
            }
            if tools.is_none() && versions.is_empty() {
                continue;
            }
            let names: Vec<String> = runtime
                .aliases
                .iter()
                .chain(std::iter::once(&runtime.name))
                .map(|name| normalize_runtime_name(name))
                .collect();
            instances.insert(
                runtime.r#ref.clone(),
                json!({"digest":digest,"tools":tools,"versions":versions,"names":names}),
            );
            let runtimes = capabilities
                .entry("runtimes".into())
                .or_insert_with(|| json!([]));
            if let Some(names) = runtimes.as_array_mut() {
                for name in runtime.aliases.iter().chain(std::iter::once(&runtime.name)) {
                    let name = normalize_runtime_name(name);
                    if !names
                        .iter()
                        .any(|candidate| candidate.as_str() == Some(&name))
                    {
                        names.push(json!(name));
                    }
                }
            }
        }
        capabilities.insert(
            "runtime_toolchains".into(),
            serde_json::Value::Object(instances),
        );
        Ok(())
    }

    /// Try executing a verification command to check if runtime is available
    async fn try_verification_command(
        cmd: &serde_json::Value,
        runtime_name: &str,
        child_environment: &ChildProcessEnvironment,
    ) -> bool {
        let binary = match cmd.get("binary").and_then(|b| b.as_str()) {
            Some(b) => b,
            None => {
                warn!(
                    "Verification command missing 'binary' field for {}",
                    runtime_name
                );
                return false;
            }
        };

        let args = cmd
            .get("args")
            .and_then(|a| a.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.to_string())
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default();

        let expected_exit_code = cmd.get("exit_code").and_then(|e| e.as_i64()).unwrap_or(0);

        let pattern = cmd.get("pattern").and_then(|p| p.as_str());

        let optional = cmd
            .get("optional")
            .and_then(|o| o.as_bool())
            .unwrap_or(false);

        debug!(
            "Trying verification: {} ({} args, expecting exit code {})",
            binary,
            args.len(),
            expected_exit_code
        );

        // Execute command
        let mut command = Command::new(binary);
        child_environment.apply(&mut command);
        command.args(&args);
        let output = async {
            let command = child_environment.sandbox_workload(command, &[])?;
            let mut command = tokio::process::Command::from(command);
            command
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true);
            tokio::time::timeout(std::time::Duration::from_secs(10), command.output())
                .await
                .map_err(std::io::Error::other)?
        }
        .await;
        let output = match output {
            Ok(output) => output,
            Err(e) => {
                if !optional {
                    debug!("Failed to execute {}: {}", binary, e);
                }
                return false;
            }
        };

        // Check exit code
        let exit_code = output.status.code().unwrap_or(-1);
        if exit_code != expected_exit_code as i32 {
            if !optional {
                debug!(
                    "Command {} exited with {} (expected {})",
                    binary, exit_code, expected_exit_code
                );
            }
            return false;
        }

        // Check pattern if specified
        if let Some(pattern_str) = pattern {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let combined_output = format!("{}{}", stdout, stderr);

            match regex::Regex::new(pattern_str) {
                Ok(re) => {
                    if re.is_match(&combined_output) {
                        debug!(
                            "✓ Runtime verified: {} (matched pattern: {})",
                            runtime_name, pattern_str
                        );
                        return true;
                    } else {
                        if !optional {
                            debug!(
                                "Command {} output did not match pattern: {}",
                                binary, pattern_str
                            );
                        }
                        return false;
                    }
                }
                Err(e) => {
                    warn!("Invalid regex pattern '{}': {}", pattern_str, e);
                    return false;
                }
            }
        }

        // No pattern specified, just check exit code (already verified above)
        debug!("✓ Runtime verified: {} (exit code match)", runtime_name);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admitted_legacy_environment(definition: serde_json::Value) -> ChildProcessEnvironment {
        let digest = crate::runtime_cache::sha256_bytes(&serde_jcs::to_vec(&definition).unwrap());
        ChildProcessEnvironment::from_parent(
            [("ATTUNE_LEGACY_RUNTIME_DIGESTS".into(), digest.into())],
            &[],
        )
        .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_catalog_probe_requires_exact_operator_admission() {
        let now = chrono::Utc::now();
        let commands = json!([{"binary": "/bin/true", "args": []}]);
        let mut runtime = Runtime {
            id: 1,
            r#ref: "fixture.custom".into(),
            pack: Some(1),
            pack_ref: Some("fixture".into()),
            description: None,
            name: "Custom".into(),
            aliases: vec![],
            distributions: json!({"verification": {"commands": commands}}),
            installation: None,
            installers: json!({}),
            execution_config: json!({}),
            auto_detected: false,
            detection_config: json!({}),
            retired_at: None,
            created: now,
            updated: now,
        };
        let environment = admitted_legacy_environment(json!({
            "runtime_ref": runtime.r#ref, "version": null, "commands": commands, "interpreter": null,
        }));
        assert!(
            !RuntimeDetector::verify_definition(
                &runtime,
                &ChildProcessEnvironment::from_parent([], &[]).unwrap(),
            )
            .await
        );
        assert!(RuntimeDetector::verify_definition(&runtime, &environment).await);
        runtime.distributions["verification"]["commands"][0]["args"] = json!(["changed"]);
        assert!(!RuntimeDetector::verify_definition(&runtime, &environment).await);
        assert!(environment.get("ATTUNE_LEGACY_RUNTIME_DIGESTS").is_none());
    }

    #[test]
    fn legacy_sensor_requires_admission_for_custom_executable_configuration() {
        use crate::models::runtime::RuntimeExecutionConfig;

        let empty = ChildProcessEnvironment::from_parent([], &[]).unwrap();
        let builtin = platform_runtime_definition("core.python", Some("3.12")).unwrap();
        let config: RuntimeExecutionConfig =
            serde_json::from_value(builtin["execution_config"].clone()).unwrap();
        assert!(
            require_legacy_sensor_runtime("core.python", Some("3.12"), &config, false, &empty)
                .is_ok()
        );
        assert!(
            require_legacy_sensor_runtime("fixture.python", None, &config, false, &empty).is_err()
        );
        assert!(require_legacy_sensor_runtime(
            "fixture.native",
            None,
            &RuntimeExecutionConfig::default(),
            true,
            &empty
        )
        .is_ok());
        for binary in ["native", "none"] {
            let direct = RuntimeExecutionConfig {
                interpreter: crate::models::runtime::InterpreterConfig {
                    binary: binary.into(),
                    args: Vec::new(),
                    file_extension: None,
                },
                ..RuntimeExecutionConfig::default()
            };
            assert!(
                require_legacy_sensor_runtime("fixture.native", None, &direct, true, &empty)
                    .is_ok()
            );
            assert!(
                require_legacy_sensor_runtime("fixture.native", None, &direct, false, &empty)
                    .is_err()
            );
        }
        let mut noop: RuntimeExecutionConfig = serde_json::from_value(json!({
            "interpreter": {"binary": "native", "args": []},
            "environment": {"env_type": "none", "dir_name": "unused", "create_command": []}
        }))
        .unwrap();
        assert!(require_legacy_sensor_runtime("fixture.native", None, &noop, true, &empty).is_ok());
        assert!(
            require_legacy_sensor_runtime("fixture.native", None, &noop, false, &empty).is_err()
        );
        noop.environment.as_mut().unwrap().env_type = "virtualenv".into();
        assert!(
            require_legacy_sensor_runtime("fixture.native", None, &noop, true, &empty).is_err()
        );
        let admitted = admitted_legacy_environment(json!({
            "runtime_ref": "fixture.python", "version": null, "sensor_execution_config": config,
        }));
        assert!(
            require_legacy_sensor_runtime("fixture.python", None, &config, false, &admitted)
                .is_ok()
        );
        let mut changed = config;
        changed.interpreter.args.push("changed".into());
        assert!(
            require_legacy_sensor_runtime("fixture.python", None, &changed, false, &admitted)
                .is_err()
        );
    }

    #[test]
    fn legacy_sensor_admits_canonical_node_version_fallback() {
        use crate::models::runtime::RuntimeExecutionConfig;

        let environment = ChildProcessEnvironment::from_parent([], &[]).unwrap();
        let builtin = platform_runtime_definition("core.nodejs", Some("22")).unwrap();
        let mut config: RuntimeExecutionConfig =
            serde_json::from_value(builtin["execution_config"].clone()).unwrap();
        assert!(require_legacy_sensor_runtime(
            "core.nodejs",
            Some("22"),
            &config,
            false,
            &environment
        )
        .is_ok());

        config.interpreter.binary = "node".into();
        assert!(require_legacy_sensor_runtime(
            "core.nodejs",
            Some("22"),
            &config,
            false,
            &environment
        )
        .is_ok());
        assert!(require_legacy_sensor_runtime(
            "fixture.nodejs",
            Some("22"),
            &config,
            false,
            &environment
        )
        .is_err());
        config.interpreter.args.push("extra-argument".into());
        assert!(require_legacy_sensor_runtime(
            "core.nodejs",
            Some("22"),
            &config,
            false,
            &environment
        )
        .is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtime_verification_uses_selected_environment() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::TempDir::new().unwrap();
        let executable = root.path().join("runtime");
        std::fs::write(&executable, "#!/bin/sh\ntest \"$LD_LIBRARY_PATH\" = /configured/library || exit 19\ntest -z \"${ATTUNE__SECURITY__JWT_SECRET+x}\" || exit 20\nprintf 'v3.14.15\\n'\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let parent = vec![
            ("LD_LIBRARY_PATH".into(), "/configured/library".into()),
            ("ATTUNE__SECURITY__JWT_SECRET".into(), "dummy-jwt".into()),
        ];
        let minimal = ChildProcessEnvironment::from_parent(parent.clone(), &[]).unwrap();
        let selected =
            ChildProcessEnvironment::from_parent(parent, &["LD_LIBRARY_PATH".into()]).unwrap();
        let command = serde_json::json!({"binary": executable, "args": [], "exit_code": 0, "pattern": "3\\.14\\.15"});
        assert!(!RuntimeDetector::try_verification_command(&command, "fixture", &minimal).await);
        assert!(RuntimeDetector::try_verification_command(&command, "fixture", &selected).await);
    }
    use serde_json::json;

    #[test]
    fn test_runtime_aliases_match_filter() {
        let aliases = vec!["python".to_string(), "python3".to_string()];
        let filter = vec!["python".to_string(), "shell".to_string()];
        assert!(runtime_aliases_match_filter(&aliases, &filter));

        let filter_no_match = vec!["node".to_string(), "ruby".to_string()];
        assert!(!runtime_aliases_match_filter(&aliases, &filter_no_match));
    }

    #[test]
    fn test_runtime_aliases_match_filter_normalizes_common_aliases() {
        let aliases = vec!["node.js".to_string()];
        let filter = vec!["node".to_string()];
        assert!(runtime_aliases_match_filter(&aliases, &filter));

        let aliases = vec!["python3".to_string()];
        let filter = vec!["python".to_string()];
        assert!(runtime_aliases_match_filter(&aliases, &filter));
    }

    #[test]
    fn test_runtime_aliases_contain_normalizes_common_aliases() {
        let aliases = vec!["nodejs".to_string()];
        assert!(runtime_aliases_contain(&aliases, "node"));
        assert!(runtime_aliases_contain(&aliases, "node.js"));
    }

    #[test]
    fn test_runtime_aliases_match_filter_case_insensitive() {
        let aliases = vec!["Python".to_string(), "python3".to_string()];
        let filter = vec!["python".to_string()];
        assert!(runtime_aliases_match_filter(&aliases, &filter));
    }

    #[test]
    fn test_runtime_aliases_match_filter_empty() {
        let aliases: Vec<String> = vec![];
        let filter = vec!["python".to_string()];
        assert!(!runtime_aliases_match_filter(&aliases, &filter));

        let aliases = vec!["python".to_string()];
        let filter: Vec<String> = vec![];
        assert!(!runtime_aliases_match_filter(&aliases, &filter));
    }

    #[test]
    fn test_runtime_aliases_contain() {
        let aliases = vec!["ruby".to_string(), "rb".to_string()];
        assert!(runtime_aliases_contain(&aliases, "ruby"));
        assert!(runtime_aliases_contain(&aliases, "rb"));
        assert!(!runtime_aliases_contain(&aliases, "python"));
    }

    #[test]
    fn test_runtime_aliases_contain_case_insensitive() {
        let aliases = vec!["ruby".to_string(), "rb".to_string()];
        assert!(runtime_aliases_contain(&aliases, "Ruby"));
        assert!(runtime_aliases_contain(&aliases, "RB"));
    }

    #[test]
    fn test_verification_command_structure() {
        let cmd = json!({
            "binary": "python3",
            "args": ["--version"],
            "exit_code": 0,
            "pattern": "Python 3\\.",
            "priority": 1
        });

        assert_eq!(cmd.get("binary").unwrap().as_str().unwrap(), "python3");
        assert!(cmd.get("args").unwrap().is_array());
        assert_eq!(cmd.get("exit_code").unwrap().as_i64().unwrap(), 0);
    }

    #[test]
    fn test_always_available_flag() {
        let verification = json!({
            "always_available": true
        });

        assert!(verification
            .get("always_available")
            .unwrap()
            .as_bool()
            .unwrap());
    }

    #[tokio::test]
    async fn test_verify_command_with_pattern() {
        // Test shell verification (should always work)
        let cmd = json!({
            "binary": "sh",
            "args": ["--version"],
            "exit_code": 0,
            "optional": true,
            "priority": 1
        });

        // This might fail on some systems, but should not panic
        let _ = RuntimeDetector::try_verification_command(&cmd, "Shell", &Default::default()).await;
    }
}
