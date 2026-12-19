use thiserror::Error;

#[derive(Debug, Error)]
pub enum RouterError {
    #[error("{scope} budget exceeded: spent ${spent_usd:.4} >= hard limit ${limit_usd:.4}")]
    BudgetExceeded {
        scope: String,
        spent_usd: f64,
        limit_usd: f64,
    },

    #[error("invalid budget configuration: {0}")]
    InvalidBudget(String),

    #[error("skill carry audit error: {0}")]
    InvalidSkillAudit(String),

    #[error("local model lease error: {0}")]
    LeaseConflict(String),

    #[error("keychain verification failed for {service}/{account}: {detail}")]
    KeychainVerificationFailed {
        service: String,
        account: String,
        detail: String,
    },

    #[error("air-gapped mode denied egress to non-local provider '{provider}'")]
    AirGappedEgressDenied { provider: String },

    #[error("local inference failed: {0}")]
    LocalInferenceFailed(String),

    #[error("missing API key for provider '{provider}': {detail}")]
    MissingApiKey { provider: String, detail: String },

    #[error("TLS error for '{endpoint}': {detail}")]
    TlsError { endpoint: String, detail: String },

    #[error("plain HTTP is only permitted for localhost endpoints; use https:// for '{endpoint}'")]
    InsecureRemoteEndpoint { endpoint: String },

    #[error("http provider error ({status}): {body}")]
    HttpStatus { status: u16, body: String },

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}
