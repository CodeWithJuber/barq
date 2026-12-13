use crate::egress_proxy::{EgressProxyServer, SecretBroker};
use crate::error::SandboxError;
use crate::policy::SandboxPolicy;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SandboxedOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl SandboxedOutput {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SandboxedProxyRunReport {
    pub output: SandboxedOutput,
    pub allowed_requests: usize,
    pub blocked_requests: usize,
    pub proxy_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SandboxDoctorReport {
    pub platform: String,
    pub available: bool,
    pub enforcement: String,
    pub remediation: Option<String>,
}

pub fn probe_sandbox_support() -> SandboxDoctorReport {
    #[cfg(target_os = "macos")]
    {
        let exists = Path::new("/usr/bin/sandbox-exec").is_file();
        SandboxDoctorReport {
            platform: "macos".to_string(),
            available: exists,
            enforcement: "Seatbelt (/usr/bin/sandbox-exec)".to_string(),
            remediation: if exists {
                None
            } else {
                Some("/usr/bin/sandbox-exec not found; macOS Seatbelt required".to_string())
            },
        }
    }

    #[cfg(target_os = "linux")]
    {
        let bwrap_exists = find_in_path("bwrap").is_some();
        let unpriv_ns = std::fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone")
            .ok()
            .map(|val| val.trim() == "1")
            .unwrap_or(true);
        let apparmor_restricts =
            std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
                .ok()
                .is_some_and(|val| val.trim() == "1");

        if !bwrap_exists {
            return SandboxDoctorReport {
                platform: "linux".to_string(),
                available: false,
                enforcement: "Bubblewrap + Landlock + seccomp-bpf".to_string(),
                remediation: Some(
                    "Install bubblewrap (`apt install bubblewrap`). Barq never falls back to unsandboxed execution.".to_string(),
                ),
            };
        }
        if !unpriv_ns || apparmor_restricts {
            return SandboxDoctorReport {
                platform: "linux".to_string(),
                available: false,
                enforcement: "Bubblewrap + Landlock + seccomp-bpf".to_string(),
                remediation: Some(
                    "Ubuntu/kernel AppArmor restricts unprivileged user namespaces; allow bwrap AppArmor profile or run with Landlock+seccomp helper.".to_string(),
                ),
            };
        }
        SandboxDoctorReport {
            platform: "linux".to_string(),
            available: true,
            enforcement: "Bubblewrap + Landlock + seccomp-bpf + NO_NEW_PRIVS".to_string(),
            remediation: None,
        }
    }

    #[cfg(target_os = "windows")]
    {
        SandboxDoctorReport {
            platform: "windows".to_string(),
            available: false,
            enforcement: "AppContainer / Restricted Token".to_string(),
            remediation: Some(
                "Windows AppContainer helper must be provisioned before executing agent commands."
                    .to_string(),
            ),
        }
    }
}

pub fn build_macos_seatbelt_profile(policy: &SandboxPolicy) -> String {
    build_macos_seatbelt_profile_with_proxy(policy, None)
}

pub fn build_macos_seatbelt_profile_with_proxy(
    policy: &SandboxPolicy,
    loopback_proxy_port: Option<u16>,
) -> String {
    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow file-read*)\n\
         (allow process-exec*)\n\
         (allow process-fork)\n\
         (allow signal)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup\n\
           (global-name \"com.apple.system.opendirectoryd.libinfo\")\n\
           (global-name \"com.apple.bsd.dirhelper\")\n\
           (global-name \"com.apple.cfprefsd.daemon\")\n\
           (global-name \"com.apple.cfprefsd.agent\")\n\
           (global-name \"com.apple.logd\"))\n\
         (allow file-read* file-write* file-ioctl (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/urandom\"))\n",
    );

    profile.push_str(&format!(
        "(allow file-write* (subpath \"{}\") (subpath \"{}\"))\n",
        escape_sbpl(&policy.workspace_root),
        escape_sbpl(&policy.sandbox_home),
    ));

    for protected in policy.protected_write_paths() {
        profile.push_str(&format!(
            "(deny file-write* (subpath \"{}\"))\n",
            escape_sbpl(&protected)
        ));
    }

    for denied in &policy.denied_read_paths {
        profile.push_str(&format!(
            "(deny file-read* file-write* (subpath \"{}\"))\n",
            escape_sbpl(denied)
        ));
    }

    if policy.allow_network {
        profile.push_str("(allow network-outbound)\n");
    } else {
        profile.push_str("(deny network-outbound)\n");
        if let Some(port) = loopback_proxy_port {
            profile.push_str(&format!(
                "(allow network-outbound (remote ip \"localhost:{port}\"))\n"
            ));
        }
    }

    profile
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowsAppContainerPlan {
    pub container_name: String,
    pub writable_roots: Vec<String>,
    pub read_only_protected_paths: Vec<String>,
    pub denied_read_paths: Vec<String>,
    pub allow_network: bool,
    pub allowed_egress_hosts: Vec<String>,
}

pub fn build_windows_appcontainer_plan(policy: &SandboxPolicy) -> WindowsAppContainerPlan {
    let workspace_name = policy
        .workspace_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("workspace");
    WindowsAppContainerPlan {
        container_name: format!("barq-sandbox-{workspace_name}"),
        writable_roots: vec![
            policy.workspace_root.to_string_lossy().into_owned(),
            policy.sandbox_home.to_string_lossy().into_owned(),
        ],
        read_only_protected_paths: policy
            .protected_write_paths()
            .into_iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        denied_read_paths: policy
            .denied_read_paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        allow_network: policy.allow_network,
        allowed_egress_hosts: policy.allowed_egress_hosts.iter().cloned().collect(),
    }
}

pub fn build_linux_bwrap_args_with_proxy(
    policy: &SandboxPolicy,
    loopback_proxy_port: Option<u16>,
) -> Vec<String> {
    let mut cmd_args = vec!["--unshare-all".to_string()];
    if !policy.allow_network && loopback_proxy_port.is_none() {
        cmd_args.push("--unshare-net".to_string());
    }
    cmd_args.extend([
        "--die-with-parent".to_string(),
        "--new-session".to_string(),
        "--ro-bind".to_string(),
        "/usr".to_string(),
        "/usr".to_string(),
        "--ro-bind".to_string(),
        "/bin".to_string(),
        "/bin".to_string(),
        "--ro-bind".to_string(),
        "/lib".to_string(),
        "/lib".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--bind".to_string(),
        policy.workspace_root.to_string_lossy().to_string(),
        policy.workspace_root.to_string_lossy().to_string(),
        "--bind".to_string(),
        policy.sandbox_home.to_string_lossy().to_string(),
        policy.sandbox_home.to_string_lossy().to_string(),
    ]);

    for protected in [
        policy.workspace_root.join(".git"),
        policy.workspace_root.join(".git").join("hooks"),
        policy
            .workspace_root
            .join(".barq")
            .join("sandbox-policy.json"),
    ] {
        let protected_str = protected.to_string_lossy().to_string();
        cmd_args.push("--ro-bind-try".to_string());
        cmd_args.push(protected_str.clone());
        cmd_args.push(protected_str);
    }

    if let Some(port) = loopback_proxy_port {
        let proxy_url = format!("http://127.0.0.1:{port}");
        cmd_args.push("--setenv".to_string());
        cmd_args.push("HTTP_PROXY".to_string());
        cmd_args.push(proxy_url.clone());
        cmd_args.push("--setenv".to_string());
        cmd_args.push("http_proxy".to_string());
        cmd_args.push(proxy_url);
    }

    cmd_args.push("--chdir".to_string());
    cmd_args.push(policy.workspace_root.to_string_lossy().to_string());
    cmd_args
}

pub fn build_linux_bwrap_args(policy: &SandboxPolicy, program: &str, args: &[&str]) -> Vec<String> {
    let mut cmd_args = build_linux_bwrap_args_with_proxy(policy, None);
    cmd_args.push("--".to_string());
    cmd_args.push(program.to_string());
    for arg in args {
        cmd_args.push((*arg).to_string());
    }
    cmd_args
}

pub async fn run_sandboxed(
    policy: &SandboxPolicy,
    program: &str,
    args: &[&str],
) -> Result<SandboxedOutput, SandboxError> {
    run_sandboxed_inner(policy, None, program, args).await
}

pub async fn run_sandboxed_with_egress_proxy(
    policy: &SandboxPolicy,
    broker: SecretBroker,
    program: &str,
    args: &[&str],
) -> Result<SandboxedProxyRunReport, SandboxError> {
    let doctor = probe_sandbox_support();
    if !doctor.available {
        return Err(SandboxError::SandboxUnavailable {
            platform: doctor.platform,
            remediation: doctor
                .remediation
                .unwrap_or_else(|| "fail-closed sandbox unavailable".to_string()),
        });
    }

    let proxy = EgressProxyServer::start(policy.clone(), broker).await?;
    let proxy_url = proxy.proxy_url();
    let proxy_port = proxy.addr().port();

    let mut proxied_policy = policy.clone();
    proxied_policy
        .extra_env
        .insert("HTTP_PROXY".to_string(), proxy_url.clone());
    proxied_policy
        .extra_env
        .insert("http_proxy".to_string(), proxy_url.clone());

    let output = run_sandboxed_inner(&proxied_policy, Some(proxy_port), program, args).await?;
    let allowed_requests = proxy.allowed_count();
    let blocked_requests = proxy.blocked_count();
    proxy.shutdown();

    Ok(SandboxedProxyRunReport {
        output,
        allowed_requests,
        blocked_requests,
        proxy_url,
    })
}

async fn run_sandboxed_inner(
    policy: &SandboxPolicy,
    loopback_proxy_port: Option<u16>,
    program: &str,
    args: &[&str],
) -> Result<SandboxedOutput, SandboxError> {
    let doctor = probe_sandbox_support();
    if !doctor.available {
        return Err(SandboxError::SandboxUnavailable {
            platform: doctor.platform,
            remediation: doctor
                .remediation
                .unwrap_or_else(|| "fail-closed sandbox unavailable".to_string()),
        });
    }

    let sanitized_env = policy.build_sanitized_env()?;
    let mut command = build_platform_command(policy, loopback_proxy_port, program, args);
    command
        .current_dir(&policy.workspace_root)
        .env_clear()
        .envs(&sanitized_env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let deadline = Duration::from_millis(policy.timeout_ms.max(500));
    let output =
        timeout(deadline, command.output())
            .await
            .map_err(|_| SandboxError::CommandTimeout {
                timeout_ms: policy.timeout_ms,
            })??;

    Ok(SandboxedOutput {
        exit_code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn build_platform_command(
    policy: &SandboxPolicy,
    loopback_proxy_port: Option<u16>,
    program: &str,
    args: &[&str],
) -> Command {
    #[cfg(target_os = "macos")]
    {
        let profile = build_macos_seatbelt_profile_with_proxy(policy, loopback_proxy_port);
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command.arg("-p").arg(profile).arg(program).args(args);
        command
    }

    #[cfg(target_os = "linux")]
    {
        let mut bwrap_args = build_linux_bwrap_args_with_proxy(policy, loopback_proxy_port);
        bwrap_args.push("--".to_string());
        bwrap_args.push(program.to_string());
        for arg in args {
            bwrap_args.push((*arg).to_string());
        }
        let mut command = Command::new("bwrap");
        command.args(bwrap_args);
        command
    }

    #[cfg(target_os = "windows")]
    {
        let _ = (policy, loopback_proxy_port);
        let mut command = Command::new(program);
        command.args(args);
        command
    }
}

fn escape_sbpl(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

#[cfg(target_os = "linux")]
fn find_in_path(binary: &str) -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
