use thiserror::Error;

#[derive(Debug, Error)]
pub enum ForgeError {
    #[error("forgekit binary or bundled resource not found: {detail}")]
    NotFound { detail: String },

    #[error("managed or system Node.js >=22 is unavailable for bundled forgekit: {detail}")]
    NodeRuntimeUnavailable { detail: String },

    #[error("forge command '{command}' failed (exit={exit_code:?}): {stderr}")]
    CommandFailed {
        command: String,
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
    },

    #[error("forge command '{command}' timed out after {timeout_ms}ms")]
    Timeout { command: String, timeout_ms: u64 },

    #[error("forge command '{command}' returned invalid JSON ({detail})")]
    InvalidJson {
        command: String,
        detail: String,
        stdout: String,
    },

    #[error("invalid bundled forgekit VERSION manifest at '{path}': {detail}")]
    InvalidVersionManifest { path: String, detail: String },

    #[error("bundled forgekit resource SHA-256 mismatch: expected {expected}, got {actual}")]
    DigestTampering { expected: String, actual: String },

    #[error("forge command registry unavailable: {0}")]
    Registry(String),

    #[error("bridge error: {0}")]
    Bridge(#[from] barq_bridge::BridgeError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}
