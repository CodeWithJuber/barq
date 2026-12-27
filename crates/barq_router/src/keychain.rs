use crate::error::RouterError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Abstraction over OS Keychain / Secret Service / encrypted vault storage.
pub trait CredentialBackend {
    fn write(&mut self, service: &str, account: &str, secret: &str) -> Result<(), RouterError>;
    fn read(&self, service: &str, account: &str) -> Result<Option<String>, RouterError>;
    fn delete(&mut self, service: &str, account: &str) -> Result<(), RouterError>;
}

/// Fail-loud credential store that performs mandatory read-back verification after every write,
/// preventing silent credential loss (Zed #64756) when OS secret services are absent or misbehaving.
pub struct VerifiedCredentialStore<B: CredentialBackend> {
    backend: B,
}

impl<B: CredentialBackend> VerifiedCredentialStore<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn store_and_verify(
        &mut self,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), RouterError> {
        if secret.is_empty() {
            return Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: "refusing to store empty credential".to_string(),
            });
        }

        self.backend.write(service, account, secret)?;
        let read_back = self.backend.read(service, account)?;
        match read_back {
            Some(ref stored) if stored == secret => Ok(()),
            Some(_) => Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: "read-back value mismatched written secret".to_string(),
            }),
            None => Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail:
                    "write reported success but read-back returned None (missing Secret Service)"
                        .to_string(),
            }),
        }
    }

    pub fn read(&self, service: &str, account: &str) -> Result<Option<String>, RouterError> {
        self.backend.read(service, account)
    }

    pub fn delete(&mut self, service: &str, account: &str) -> Result<(), RouterError> {
        self.backend.delete(service, account)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultEntry {
    cipher_hex: String,
    mac_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct VaultFile {
    entries: BTreeMap<String, VaultEntry>,
}

/// Opt-in local file vault fallback with 0600 permissions and SHA-256 stream-masking + MAC
/// for headless/Linux environments lacking `org.freedesktop.secrets`.
#[derive(Debug, Clone)]
pub struct LocalVaultFallback {
    path: PathBuf,
    master_key: [u8; 32],
}

impl LocalVaultFallback {
    pub fn open(path: impl AsRef<Path>, passphrase: &str) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"barq-local-vault-v1:");
        hasher.update(passphrase.as_bytes());
        let master_key: [u8; 32] = hasher.finalize().into();
        Self {
            path: path.as_ref().to_path_buf(),
            master_key,
        }
    }

    fn load_file(&self) -> Result<VaultFile, RouterError> {
        if !self.path.is_file() {
            return Ok(VaultFile::default());
        }
        let raw = fs::read_to_string(&self.path)?;
        if raw.trim().is_empty() {
            return Ok(VaultFile::default());
        }
        Ok(serde_json::from_str(&raw)?)
    }

    fn save_file(&self, vault: &VaultFile) -> Result<(), RouterError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let encoded = serde_json::to_string_pretty(vault)?;
        fs::write(&self.path, encoded)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(0o600);
            fs::set_permissions(&self.path, perms)?;
        }
        Ok(())
    }

    fn entry_key(service: &str, account: &str) -> String {
        format!("{service}::{account}")
    }

    fn xor_stream(&self, entry_key: &str, bytes: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(bytes.len());
        let mut counter: u64 = 0;
        let mut offset = 0usize;
        while offset < bytes.len() {
            let mut hasher = Sha256::new();
            hasher.update(self.master_key);
            hasher.update(entry_key.as_bytes());
            hasher.update(counter.to_le_bytes());
            let block: [u8; 32] = hasher.finalize().into();
            let take = (bytes.len() - offset).min(32);
            for idx in 0..take {
                output.push(bytes[offset + idx] ^ block[idx]);
            }
            offset += take;
            counter += 1;
        }
        output
    }

    fn compute_mac(&self, entry_key: &str, cipher: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.master_key);
        hasher.update(entry_key.as_bytes());
        hasher.update(cipher);
        hex::encode(hasher.finalize())
    }
}

impl CredentialBackend for LocalVaultFallback {
    fn write(&mut self, service: &str, account: &str, secret: &str) -> Result<(), RouterError> {
        let mut vault = self.load_file()?;
        let key = Self::entry_key(service, account);
        let cipher = self.xor_stream(&key, secret.as_bytes());
        let mac_hex = self.compute_mac(&key, &cipher);
        vault.entries.insert(
            key,
            VaultEntry {
                cipher_hex: hex::encode(cipher),
                mac_hex,
            },
        );
        self.save_file(&vault)
    }

    fn read(&self, service: &str, account: &str) -> Result<Option<String>, RouterError> {
        let vault = self.load_file()?;
        let key = Self::entry_key(service, account);
        let Some(entry) = vault.entries.get(&key) else {
            return Ok(None);
        };
        let cipher = hex::decode(&entry.cipher_hex).map_err(|err| {
            RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: format!("corrupt vault hex: {err}"),
            }
        })?;
        let expected_mac = self.compute_mac(&key, &cipher);
        if expected_mac != entry.mac_hex {
            return Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: "vault MAC verification failed".to_string(),
            });
        }
        let plain = self.xor_stream(&key, &cipher);
        let text =
            String::from_utf8(plain).map_err(|err| RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: format!("invalid utf8 in vault entry: {err}"),
            })?;
        Ok(Some(text))
    }

    fn delete(&mut self, service: &str, account: &str) -> Result<(), RouterError> {
        let mut vault = self.load_file()?;
        vault.entries.remove(&Self::entry_key(service, account));
        self.save_file(&vault)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OsKeychainFlavor {
    MacosSecurity,
    LinuxSecretTool,
}

/// Fail-loud async OS keychain wrapper (`security` on macOS, `secret-tool` on Linux)
/// enforcing mandatory read-back verification after every write (Zed #64756).
#[derive(Debug, Clone)]
pub struct AsyncOsKeychain {
    binary: PathBuf,
    flavor: OsKeychainFlavor,
}

impl Default for AsyncOsKeychain {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncOsKeychain {
    pub fn new() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self {
                binary: PathBuf::from("/usr/bin/security"),
                flavor: OsKeychainFlavor::MacosSecurity,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self {
                binary: PathBuf::from("secret-tool"),
                flavor: OsKeychainFlavor::LinuxSecretTool,
            }
        }
    }

    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        #[cfg(target_os = "macos")]
        let flavor = OsKeychainFlavor::MacosSecurity;
        #[cfg(not(target_os = "macos"))]
        let flavor = OsKeychainFlavor::LinuxSecretTool;
        Self {
            binary: binary.into(),
            flavor,
        }
    }

    pub fn with_macos_security_binary(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            flavor: OsKeychainFlavor::MacosSecurity,
        }
    }

    pub fn with_linux_secret_tool_binary(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            flavor: OsKeychainFlavor::LinuxSecretTool,
        }
    }

    pub async fn store_and_verify(
        &self,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), RouterError> {
        if secret.is_empty() {
            return Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: "refusing to store empty credential".to_string(),
            });
        }

        self.write_raw(service, account, secret).await?;
        let read_back = self.read(service, account).await?;
        match read_back {
            Some(ref stored) if stored == secret => Ok(()),
            Some(_) => Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: "read-back value mismatched written secret".to_string(),
            }),
            None => Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: "write reported success but read-back returned empty output".to_string(),
            }),
        }
    }

    async fn write_raw(
        &self,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), RouterError> {
        let mut command = Command::new(&self.binary);
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        match self.flavor {
            OsKeychainFlavor::MacosSecurity => {
                command.args([
                    "add-generic-password",
                    "-U",
                    "-a",
                    account,
                    "-s",
                    service,
                    "-w",
                    secret,
                ]);
                let output = command.output().await.map_err(|err| {
                    RouterError::KeychainVerificationFailed {
                        service: service.to_string(),
                        account: account.to_string(),
                        detail: format!(
                            "failed to execute keychain CLI '{}': {err}",
                            self.binary.display()
                        ),
                    }
                })?;
                if !output.status.success() {
                    return Err(RouterError::KeychainVerificationFailed {
                        service: service.to_string(),
                        account: account.to_string(),
                        detail: format!(
                            "keychain write exited with {}: {}",
                            output.status,
                            String::from_utf8_lossy(&output.stderr).trim()
                        ),
                    });
                }
            }
            OsKeychainFlavor::LinuxSecretTool => {
                let label = format!("{service}/{account}");
                command
                    .args([
                        "store", "--label", &label, "service", service, "account", account,
                    ])
                    .stdin(Stdio::piped());
                let mut child =
                    command
                        .spawn()
                        .map_err(|err| RouterError::KeychainVerificationFailed {
                            service: service.to_string(),
                            account: account.to_string(),
                            detail: format!(
                                "failed to spawn keychain CLI '{}': {err}",
                                self.binary.display()
                            ),
                        })?;
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(secret.as_bytes()).await.map_err(|err| {
                        RouterError::KeychainVerificationFailed {
                            service: service.to_string(),
                            account: account.to_string(),
                            detail: format!("failed writing secret to keychain stdin: {err}"),
                        }
                    })?;
                    stdin.shutdown().await.map_err(|err| {
                        RouterError::KeychainVerificationFailed {
                            service: service.to_string(),
                            account: account.to_string(),
                            detail: format!("failed closing keychain stdin: {err}"),
                        }
                    })?;
                }
                let output = child.wait_with_output().await.map_err(|err| {
                    RouterError::KeychainVerificationFailed {
                        service: service.to_string(),
                        account: account.to_string(),
                        detail: format!("failed waiting on keychain CLI: {err}"),
                    }
                })?;
                if !output.status.success() {
                    return Err(RouterError::KeychainVerificationFailed {
                        service: service.to_string(),
                        account: account.to_string(),
                        detail: format!(
                            "keychain write exited with {}: {}",
                            output.status,
                            String::from_utf8_lossy(&output.stderr).trim()
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    pub async fn read(&self, service: &str, account: &str) -> Result<Option<String>, RouterError> {
        let mut command = Command::new(&self.binary);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        match self.flavor {
            OsKeychainFlavor::MacosSecurity => {
                command.args(["find-generic-password", "-a", account, "-s", service, "-w"]);
            }
            OsKeychainFlavor::LinuxSecretTool => {
                command.args(["lookup", "service", service, "account", account]);
            }
        }

        let output =
            command
                .output()
                .await
                .map_err(|err| RouterError::KeychainVerificationFailed {
                    service: service.to_string(),
                    account: account.to_string(),
                    detail: format!(
                        "failed to execute keychain CLI '{}': {err}",
                        self.binary.display()
                    ),
                })?;

        if !output.status.success() {
            return Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: format!(
                    "keychain read exited with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            });
        }

        let raw_text = String::from_utf8(output.stdout).map_err(|err| {
            RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: format!("keychain output was not valid UTF-8: {err}"),
            }
        })?;
        let trimmed = raw_text.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(trimmed.to_string()))
        }
    }

    pub async fn delete(&self, service: &str, account: &str) -> Result<(), RouterError> {
        let mut command = Command::new(&self.binary);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        match self.flavor {
            OsKeychainFlavor::MacosSecurity => {
                command.args(["delete-generic-password", "-a", account, "-s", service]);
            }
            OsKeychainFlavor::LinuxSecretTool => {
                command.args(["clear", "service", service, "account", account]);
            }
        }

        let output =
            command
                .output()
                .await
                .map_err(|err| RouterError::KeychainVerificationFailed {
                    service: service.to_string(),
                    account: account.to_string(),
                    detail: format!(
                        "failed to execute keychain CLI '{}': {err}",
                        self.binary.display()
                    ),
                })?;

        if !output.status.success() {
            return Err(RouterError::KeychainVerificationFailed {
                service: service.to_string(),
                account: account.to_string(),
                detail: format!(
                    "keychain delete exited with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            });
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// Two tests write a script and run it straight away. If the other one forks in between, the
    /// forked child briefly holds the script's write handle and Linux refuses to run the file
    /// ("Text file busy", ETXTBSY; seen on CI). So they take turns, as in `barq_ui::daemon_client`.
    static SCRIPT_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn async_os_keychain_fails_loud_when_binary_missing_or_empty_readback() {
        let _turn = SCRIPT_TURN.lock().await;
        let missing = AsyncOsKeychain::with_binary("/nonexistent/barq-keychain-cli");
        let missing_err = missing
            .store_and_verify("barq", "openai", "sk-test-123")
            .await;
        assert!(matches!(
            missing_err,
            Err(RouterError::KeychainVerificationFailed { .. })
        ));

        #[cfg(unix)]
        {
            let temp_dir = tempfile::TempDir::new().expect("temp dir");
            let empty_script = temp_dir.path().join("empty_keychain.sh");
            fs::write(
                &empty_script,
                "#!/bin/sh\nif [ \"$1\" = \"store\" ]; then\n  cat >/dev/null\nfi\nexit 0\n",
            )
            .expect("write empty script");
            fs::set_permissions(&empty_script, fs::Permissions::from_mode(0o755))
                .expect("chmod empty script");

            for empty_kc in [
                AsyncOsKeychain::with_macos_security_binary(&empty_script),
                AsyncOsKeychain::with_linux_secret_tool_binary(&empty_script),
            ] {
                let empty_err = empty_kc
                    .store_and_verify("barq", "openai", "sk-test-123")
                    .await;
                assert!(matches!(
                    empty_err,
                    Err(RouterError::KeychainVerificationFailed { ref detail, .. })
                        if detail.contains("empty output")
                ));
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn async_os_keychain_detects_nonzero_exit_and_mismatch_and_verifies_roundtrip() {
        let _turn = SCRIPT_TURN.lock().await;
        let temp_dir = tempfile::TempDir::new().expect("temp dir");
        let failing_script = temp_dir.path().join("fail_keychain.sh");
        fs::write(
            &failing_script,
            "#!/bin/sh\necho 'keychain locked' >&2\nexit 1\n",
        )
        .expect("write fail script");
        fs::set_permissions(&failing_script, fs::Permissions::from_mode(0o755))
            .expect("chmod fail script");

        let failing_kc = AsyncOsKeychain::with_binary(&failing_script);
        let fail_err = failing_kc.read("barq", "anthropic").await;
        assert!(matches!(
            fail_err,
            Err(RouterError::KeychainVerificationFailed { ref detail, .. })
                if detail.contains("keychain locked")
        ));

        let mismatch_script = temp_dir.path().join("mismatch_keychain.sh");
        fs::write(
            &mismatch_script,
            "#!/bin/sh\ncase \"$1\" in\n  store)\n    cat >/dev/null\n    ;;\n  find-generic-password|lookup)\n    echo \"wrong-secret\"\n    ;;\nesac\nexit 0\n",
        )
        .expect("write mismatch script");
        fs::set_permissions(&mismatch_script, fs::Permissions::from_mode(0o755))
            .expect("chmod mismatch script");

        for mismatch_kc in [
            AsyncOsKeychain::with_macos_security_binary(&mismatch_script),
            AsyncOsKeychain::with_linux_secret_tool_binary(&mismatch_script),
        ] {
            let mismatch_err = mismatch_kc
                .store_and_verify("barq", "anthropic", "expected-secret")
                .await;
            assert!(matches!(
                mismatch_err,
                Err(RouterError::KeychainVerificationFailed { ref detail, .. })
                    if detail.contains("mismatched")
            ));
        }

        // Working file-backed mock script verifying store_and_verify + read + delete for both flavors.
        let backing_file = temp_dir.path().join("stored_secret.txt");
        let working_script = temp_dir.path().join("ok_keychain.sh");
        fs::write(
            &working_script,
            format!(
                "#!/bin/sh\nSTORE=\"{}\"\ncase \"$1\" in\n  add-generic-password)\n    printf '%s' \"$8\" > \"$STORE\"\n    ;;\n  store)\n    cat > \"$STORE\"\n    ;;\n  find-generic-password|lookup)\n    if [ -f \"$STORE\" ]; then cat \"$STORE\"; echo ''; fi\n    ;;\n  delete-generic-password|clear)\n    rm -f \"$STORE\"\n    ;;\nesac\nexit 0\n",
                backing_file.display()
            ),
        )
        .expect("write working script");
        fs::set_permissions(&working_script, fs::Permissions::from_mode(0o755))
            .expect("chmod working script");

        for ok_kc in [
            AsyncOsKeychain::with_macos_security_binary(&working_script),
            AsyncOsKeychain::with_linux_secret_tool_binary(&working_script),
        ] {
            ok_kc
                .store_and_verify("barq", "anthropic", "sk-live-verified")
                .await
                .expect("store and verify succeeds");
            assert_eq!(
                ok_kc
                    .read("barq", "anthropic")
                    .await
                    .expect("read succeeds"),
                Some("sk-live-verified".to_string())
            );
            ok_kc
                .delete("barq", "anthropic")
                .await
                .expect("delete succeeds");
            assert_eq!(
                ok_kc
                    .read("barq", "anthropic")
                    .await
                    .expect("read after delete"),
                None
            );
        }
    }
}
