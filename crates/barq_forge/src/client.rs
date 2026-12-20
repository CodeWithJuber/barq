use crate::error::ForgeError;
use crate::registry::{ForgeRegistry, REGISTRY_DUMP_SCRIPT};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub const MANAGED_NODE_VERSION: &str = "v24.22.1";
const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 60_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForgeVersionManifest {
    pub package: String,
    pub version: String,
    pub license: String,
    pub entrypoint: String,
    pub sha256: String,
}

impl ForgeVersionManifest {
    pub fn parse_from_dir(resource_dir: &Path) -> Result<Self, ForgeError> {
        let version_path = resource_dir.join("VERSION");
        let raw = std::fs::read_to_string(&version_path).map_err(|err| {
            ForgeError::InvalidVersionManifest {
                path: version_path.display().to_string(),
                detail: err.to_string(),
            }
        })?;
        let mut fields = BTreeMap::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((key, value)) = trimmed.split_once('=') else {
                continue;
            };
            fields.insert(key.trim().to_string(), value.trim().to_string());
        }

        let require_field = |key: &str| -> Result<String, ForgeError> {
            fields
                .get(key)
                .filter(|value| !value.is_empty())
                .cloned()
                .ok_or_else(|| ForgeError::InvalidVersionManifest {
                    path: version_path.display().to_string(),
                    detail: format!("missing required field '{key}'"),
                })
        };

        let manifest = Self {
            package: require_field("package")?,
            version: require_field("version")?,
            license: require_field("license")?,
            entrypoint: require_field("entrypoint")?,
            sha256: require_field("sha256")?,
        };
        if manifest.sha256.len() != 64 || !manifest.sha256.chars().all(|ch| ch.is_ascii_hexdigit())
        {
            return Err(ForgeError::InvalidVersionManifest {
                path: version_path.display().to_string(),
                detail: format!("invalid sha256 hex digest '{}'", manifest.sha256),
            });
        }
        Ok(manifest)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ForgeBinaryResolution {
    Bundled {
        node_path: PathBuf,
        cli_js: PathBuf,
        resource_dir: PathBuf,
        manifest: ForgeVersionManifest,
    },
    SystemForge {
        forge_path: PathBuf,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForgeDoctorItem {
    pub status: String,
    pub label: String,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForgeDoctorReport {
    pub results: Vec<ForgeDoctorItem>,
    pub forgekit_version: Option<String>,
    pub node_version: Option<String>,
    pub ok_count: usize,
    pub warn_count: usize,
    pub fail_count: usize,
    pub overall_ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForgeInitSyncReport {
    pub init_stdout: String,
    pub sync_stdout: String,
    pub doctor: ForgeDoctorReport,
}

#[derive(Debug, Clone)]
pub struct ForgeDiscoveryOptions {
    pub explicit_node: Option<PathBuf>,
    pub explicit_resource_dir: Option<PathBuf>,
    pub allow_path_lookup: bool,
}

impl Default for ForgeDiscoveryOptions {
    fn default() -> Self {
        Self {
            explicit_node: None,
            explicit_resource_dir: None,
            allow_path_lookup: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ForgeClient {
    resolution: ForgeBinaryResolution,
    timeout_ms: u64,
}

impl ForgeClient {
    pub fn discover() -> Result<Self, ForgeError> {
        Self::discover_with_options(ForgeDiscoveryOptions::default())
    }

    pub fn discover_with_options(options: ForgeDiscoveryOptions) -> Result<Self, ForgeError> {
        let bundled_dir = resolve_bundled_forgekit_dir(options.explicit_resource_dir.as_deref());

        if let Some(resource_dir) = bundled_dir {
            let manifest = ForgeVersionManifest::parse_from_dir(&resource_dir)?;
            let cli_js = resource_dir.join(&manifest.entrypoint);
            if !cli_js.is_file() {
                return Err(ForgeError::NotFound {
                    detail: format!(
                        "bundled forgekit entrypoint '{}' does not exist",
                        cli_js.display()
                    ),
                });
            }

            if let Some(node_path) =
                resolve_node_binary(options.explicit_node.as_deref(), options.allow_path_lookup)
            {
                return Ok(Self {
                    resolution: ForgeBinaryResolution::Bundled {
                        node_path,
                        cli_js,
                        resource_dir,
                        manifest,
                    },
                    timeout_ms: DEFAULT_COMMAND_TIMEOUT_MS,
                });
            }

            if options.allow_path_lookup
                && let Some(forge_path) = find_executable_in_path(forge_binary_name())
            {
                return Ok(Self {
                    resolution: ForgeBinaryResolution::SystemForge { forge_path },
                    timeout_ms: DEFAULT_COMMAND_TIMEOUT_MS,
                });
            }

            return Err(ForgeError::NodeRuntimeUnavailable {
                detail: format!(
                    "found bundled forgekit v{} at '{}', but neither Barq managed Node {} nor system 'node' was found",
                    manifest.version,
                    resource_dir.display(),
                    MANAGED_NODE_VERSION
                ),
            });
        }

        if options.allow_path_lookup
            && let Some(forge_path) = find_executable_in_path(forge_binary_name())
        {
            return Ok(Self {
                resolution: ForgeBinaryResolution::SystemForge { forge_path },
                timeout_ms: DEFAULT_COMMAND_TIMEOUT_MS,
            });
        }

        Err(ForgeError::NotFound {
            detail:
                "neither bundled resources/forgekit nor a system 'forge' binary could be located"
                    .to_string(),
        })
    }

    pub fn from_system_forge(forge_path: impl Into<PathBuf>) -> Self {
        Self {
            resolution: ForgeBinaryResolution::SystemForge {
                forge_path: forge_path.into(),
            },
            timeout_ms: DEFAULT_COMMAND_TIMEOUT_MS,
        }
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    pub fn resolution(&self) -> &ForgeBinaryResolution {
        &self.resolution
    }

    pub fn version_manifest(&self) -> Option<&ForgeVersionManifest> {
        match &self.resolution {
            ForgeBinaryResolution::Bundled { manifest, .. } => Some(manifest),
            ForgeBinaryResolution::SystemForge { .. } => None,
        }
    }

    pub fn verify_bundle_digest(&self) -> Result<(), ForgeError> {
        let ForgeBinaryResolution::Bundled {
            resource_dir,
            manifest,
            ..
        } = &self.resolution
        else {
            return Ok(());
        };
        let actual = compute_directory_sha256(resource_dir)?;
        if actual != manifest.sha256 {
            return Err(ForgeError::DigestTampering {
                expected: manifest.sha256.clone(),
                actual,
            });
        }
        Ok(())
    }

    pub fn command_and_args(&self, subcommand_args: &[&str]) -> (PathBuf, Vec<String>) {
        match &self.resolution {
            ForgeBinaryResolution::Bundled {
                node_path, cli_js, ..
            } => {
                let mut args = Vec::with_capacity(subcommand_args.len() + 1);
                args.push(cli_js.to_string_lossy().into_owned());
                args.extend(subcommand_args.iter().map(|arg| (*arg).to_string()));
                (node_path.clone(), args)
            }
            ForgeBinaryResolution::SystemForge { forge_path } => (
                forge_path.clone(),
                subcommand_args
                    .iter()
                    .map(|arg| (*arg).to_string())
                    .collect(),
            ),
        }
    }

    pub async fn run_raw(
        &self,
        repo_root: &Path,
        command: &str,
        args: &[&str],
    ) -> Result<String, ForgeError> {
        let mut cmd_args = Vec::with_capacity(args.len() + 1);
        cmd_args.push(command);
        cmd_args.extend_from_slice(args);
        let (program, full_args) = self.command_and_args(&cmd_args);

        let mut process = Command::new(&program);
        process
            .args(&full_args)
            .current_dir(repo_root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let timeout_ms = self.timeout_ms;
        let output = tokio::time::timeout(Duration::from_millis(timeout_ms), process.output())
            .await
            .map_err(|_| ForgeError::Timeout {
                command: command.to_string(),
                timeout_ms,
            })??;

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if !output.status.success() {
            return Err(ForgeError::CommandFailed {
                command: command.to_string(),
                exit_code: output.status.code(),
                stdout,
                stderr,
            });
        }
        Ok(stdout)
    }

    pub async fn run(
        &self,
        repo_root: &Path,
        command: &str,
        args: &[&str],
    ) -> Result<serde_json::Value, ForgeError> {
        let stdout = self.run_raw(repo_root, command, args).await?;
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Err(ForgeError::InvalidJson {
                command: command.to_string(),
                detail: "command produced empty stdout instead of JSON".to_string(),
                stdout,
            });
        }
        serde_json::from_str(trimmed).map_err(|err| ForgeError::InvalidJson {
            command: command.to_string(),
            detail: err.to_string(),
            stdout,
        })
    }

    /// Reads the bundled command registry. Only the bundled ForgeKit is supported: a system
    /// `forge` binary has no stable way to export its registry, so Barq says so instead of guessing.
    pub async fn load_registry(&self) -> Result<ForgeRegistry, ForgeError> {
        let ForgeBinaryResolution::Bundled {
            node_path,
            resource_dir,
            ..
        } = &self.resolution
        else {
            return Err(ForgeError::Registry(
                "the command registry needs the bundled ForgeKit".to_string(),
            ));
        };
        let mut process = Command::new(node_path);
        process
            .args(["--input-type=module", "-e", REGISTRY_DUMP_SCRIPT])
            .arg(resource_dir.join("src").join("commands.js"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let timeout_ms = self.timeout_ms;
        let output = tokio::time::timeout(Duration::from_millis(timeout_ms), process.output())
            .await
            .map_err(|_| ForgeError::Timeout {
                command: "registry".to_string(),
                timeout_ms,
            })??;
        if !output.status.success() {
            return Err(ForgeError::CommandFailed {
                command: "registry".to_string(),
                exit_code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        ForgeRegistry::parse_json(&String::from_utf8_lossy(&output.stdout))
    }

    pub async fn doctor(&self, repo_root: &Path) -> Result<ForgeDoctorReport, ForgeError> {
        let value = self.run(repo_root, "doctor", &["--json"]).await?;
        let fallback_version = self
            .version_manifest()
            .map(|manifest| manifest.version.clone());
        parse_doctor_json_value(&value, fallback_version.as_deref())
    }

    pub async fn substrate(
        &self,
        repo_root: &Path,
        target: Option<&str>,
    ) -> Result<serde_json::Value, ForgeError> {
        match target.filter(|value| !value.trim().is_empty()) {
            Some(target_arg) => {
                self.run(repo_root, "substrate", &[target_arg, "--json"])
                    .await
            }
            None => self.run(repo_root, "substrate", &["--json"]).await,
        }
    }

    pub async fn verify(
        &self,
        repo_root: &Path,
        base_ref: Option<&str>,
    ) -> Result<serde_json::Value, ForgeError> {
        match base_ref.filter(|value| !value.trim().is_empty()) {
            Some(base) => {
                self.run(repo_root, "verify", &["--base", base, "--json"])
                    .await
            }
            None => self.run(repo_root, "verify", &["--json"]).await,
        }
    }

    pub async fn impact(
        &self,
        repo_root: &Path,
        symbol_or_file: &str,
    ) -> Result<serde_json::Value, ForgeError> {
        self.run(repo_root, "impact", &[symbol_or_file, "--json"])
            .await
    }

    pub async fn preflight(
        &self,
        repo_root: &Path,
        task_summary: Option<&str>,
    ) -> Result<serde_json::Value, ForgeError> {
        match task_summary.filter(|value| !value.trim().is_empty()) {
            Some(summary) => self.run(repo_root, "preflight", &[summary, "--json"]).await,
            None => self.run(repo_root, "preflight", &["--json"]).await,
        }
    }

    pub async fn recall(
        &self,
        repo_root: &Path,
        query: &str,
    ) -> Result<serde_json::Value, ForgeError> {
        self.run(repo_root, "recall", &["raw", query, "--json"])
            .await
    }

    pub async fn cost(&self, repo_root: &Path) -> Result<serde_json::Value, ForgeError> {
        self.run(repo_root, "cost", &["--json"]).await
    }

    pub async fn budget(&self, repo_root: &Path) -> Result<serde_json::Value, ForgeError> {
        self.run(repo_root, "budget", &["status", "--json"]).await
    }

    pub async fn init_and_sync(&self, repo_root: &Path) -> Result<ForgeInitSyncReport, ForgeError> {
        let init_stdout = self.run_raw(repo_root, "init", &[]).await?;
        let sync_stdout = self.run_raw(repo_root, "sync", &[]).await?;
        let doctor = self.doctor(repo_root).await?;
        Ok(ForgeInitSyncReport {
            init_stdout,
            sync_stdout,
            doctor,
        })
    }
}

pub fn parse_doctor_json_value(
    value: &serde_json::Value,
    fallback_forgekit_version: Option<&str>,
) -> Result<ForgeDoctorReport, ForgeError> {
    #[derive(Deserialize)]
    struct RawDoctorPayload {
        results: Vec<ForgeDoctorItem>,
    }

    let parsed: RawDoctorPayload =
        serde_json::from_value(value.clone()).map_err(|err| ForgeError::InvalidJson {
            command: "doctor".to_string(),
            detail: err.to_string(),
            stdout: value.to_string(),
        })?;

    let mut ok_count = 0usize;
    let mut warn_count = 0usize;
    let mut fail_count = 0usize;
    let mut node_version = None;
    let mut forgekit_version = None;

    for item in &parsed.results {
        match item.status.to_ascii_lowercase().as_str() {
            "ok" => ok_count += 1,
            "warn" => warn_count += 1,
            _ => fail_count += 1,
        }
        if item.label == "node" && !item.note.trim().is_empty() {
            node_version = Some(item.note.trim().to_string());
        }
        if item.label.contains("brand")
            && let Some((_, rest)) = item.note.split_once("forgekit ")
        {
            forgekit_version = Some(rest.trim().trim_start_matches('v').to_string());
        }
    }

    if forgekit_version.is_none() {
        forgekit_version = fallback_forgekit_version.map(str::to_string);
    }

    Ok(ForgeDoctorReport {
        results: parsed.results,
        forgekit_version,
        node_version,
        ok_count,
        warn_count,
        fail_count,
        overall_ok: fail_count == 0,
    })
}

/// Version of the ForgeKit bundled with this build, from its `VERSION` file. A file read only: no
/// Node, no subprocess and no workspace consent, so it is known before the doctor has ever run.
/// Resolved once; `None` when no bundle is found or its manifest does not parse.
pub fn bundled_forgekit_version() -> Option<String> {
    static VERSION: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VERSION
        .get_or_init(|| {
            let dir = resolve_bundled_forgekit_dir(None)?;
            ForgeVersionManifest::parse_from_dir(&dir)
                .ok()
                .map(|manifest| manifest.version)
        })
        .clone()
}

pub fn resolve_bundled_forgekit_dir(explicit_resource_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = explicit_resource_dir {
        return (dir.join("VERSION").is_file() && dir.join("src").join("cli.js").is_file())
            .then(|| dir.to_path_buf());
    }

    let mut candidates = Vec::new();
    if let Ok(env_dir) = std::env::var("BARQ_FORGEKIT_DIR")
        && !env_dir.trim().is_empty()
    {
        candidates.push(PathBuf::from(env_dir));
    }
    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        // macOS .app/Contents/MacOS/../Resources/forgekit
        if let Some(contents_dir) = exe_dir.parent() {
            candidates.push(contents_dir.join("Resources").join("forgekit"));
        }
        // Linux / Windows bundle directory beside executable
        candidates.push(exe_dir.join("resources").join("forgekit"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("resources").join("forgekit"));
    }
    if let Some(manifest_dir) = option_env!("CARGO_MANIFEST_DIR")
        && let Some(repo_root) = Path::new(manifest_dir).parent().and_then(Path::parent)
    {
        candidates.push(repo_root.join("resources").join("forgekit"));
    }

    candidates
        .into_iter()
        .find(|dir| dir.join("VERSION").is_file() && dir.join("src").join("cli.js").is_file())
}

pub fn resolve_node_binary(
    explicit_node: Option<&Path>,
    allow_path_lookup: bool,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit_node {
        return explicit.is_file().then(|| explicit.to_path_buf());
    }
    if let Ok(env_node) = std::env::var("BARQ_NODE_BIN")
        && !env_node.trim().is_empty()
    {
        let candidate = PathBuf::from(env_node);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    for managed_candidate in managed_node_binary_candidates() {
        if managed_candidate.is_file() {
            return Some(managed_candidate);
        }
    }
    if allow_path_lookup {
        return find_executable_in_path(node_binary_name());
    }
    None
}

pub fn managed_node_binary_candidates() -> Vec<PathBuf> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "win",
        _ => return Vec::new(),
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return Vec::new(),
    };
    let folder = format!("node-{MANAGED_NODE_VERSION}-{os}-{arch}");
    let node_rel = if cfg!(windows) {
        "node.exe"
    } else {
        "bin/node"
    };

    let mut data_roots = Vec::new();
    #[cfg(target_os = "macos")]
    if let Ok(home) = std::env::var("HOME") {
        let app_support = PathBuf::from(home)
            .join("Library")
            .join("Application Support");
        data_roots.push(app_support.join("Barq"));
        data_roots.push(app_support.join("Zed"));
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(xdg_data) = std::env::var("XDG_DATA_HOME")
            && !xdg_data.trim().is_empty()
        {
            let base = PathBuf::from(xdg_data);
            data_roots.push(base.join("barq"));
            data_roots.push(base.join("zed"));
        } else if let Ok(home) = std::env::var("HOME") {
            let base = PathBuf::from(home).join(".local").join("share");
            data_roots.push(base.join("barq"));
            data_roots.push(base.join("zed"));
        }
    }
    #[cfg(target_os = "windows")]
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA")
        && !local_app_data.trim().is_empty()
    {
        let base = PathBuf::from(local_app_data);
        data_roots.push(base.join("Barq"));
        data_roots.push(base.join("Zed"));
    }

    data_roots
        .into_iter()
        .map(|root| root.join("node").join(&folder).join(node_rel))
        .collect()
}

pub fn compute_directory_sha256(resource_dir: &Path) -> Result<String, ForgeError> {
    let mut entries = Vec::new();
    collect_files_sorted(resource_dir, resource_dir, &mut entries)?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut hasher = Sha256::new();
    for (rel_path, full_path) in entries {
        hasher.update(rel_path.as_bytes());
        hasher.update(b"\0");
        let bytes = std::fs::read(&full_path)?;
        hasher.update(&bytes);
        hasher.update(b"\0");
    }
    Ok(hex::encode(hasher.finalize()))
}

fn collect_files_sorted(
    root: &Path,
    current: &Path,
    output: &mut Vec<(String, PathBuf)>,
) -> Result<(), ForgeError> {
    let mut dir_entries: Vec<PathBuf> = std::fs::read_dir(current)?
        .filter_map(|entry| entry.ok().map(|item| item.path()))
        .collect();
    dir_entries.sort();

    for path in dir_entries {
        if path.is_dir() {
            collect_files_sorted(root, &path, output)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if rel == "VERSION" {
                continue;
            }
            output.push((rel, path));
        }
    }
    Ok(())
}

fn find_executable_in_path(binary_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn node_binary_name() -> &'static str {
    if cfg!(windows) { "node.exe" } else { "node" }
}

fn forge_binary_name() -> &'static str {
    if cfg!(windows) { "forge.cmd" } else { "forge" }
}
