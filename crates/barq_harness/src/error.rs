use thiserror::Error;

#[derive(Debug, Error)]
pub enum HarnessError {
    #[error("hashline mismatch at line {line}: expected '{expected}', got '{actual}'")]
    HashMismatch {
        line: usize,
        expected: String,
        actual: String,
    },

    #[error("line {line} is out of bounds (file has {max_line} line(s))")]
    LineOutOfBounds { line: usize, max_line: usize },

    #[error("invalid phase transition from {from:?} to {to:?}")]
    InvalidPhaseTransition { from: String, to: String },

    #[error("verification gate blocked ship phase: {0}")]
    VerificationGateBlocked(String),

    #[error("doom-loop breaker tripped after {strikes} consecutive identical errors: {signature}")]
    DoomLoopTripped { strikes: usize, signature: String },

    #[error(
        "invalid LSP edit range ({start_line}:{start_character}..{end_line}:{end_character}): {reason}"
    )]
    InvalidLspEditRange {
        start_line: u32,
        start_character: u32,
        end_line: u32,
        end_character: u32,
        reason: String,
    },

    #[error(
        "LSP position {line}:{character} is out of bounds (max line index {max_line}, line UTF-16 length {max_utf16_col})"
    )]
    LspPositionOutOfBounds {
        line: u32,
        character: u32,
        max_line: usize,
        max_utf16_col: usize,
    },

    #[error(
        "overlapping LSP text edits at {first_line}:{first_character} and {second_line}:{second_character}"
    )]
    OverlappingLspEdits {
        first_line: u32,
        first_character: u32,
        second_line: u32,
        second_character: u32,
    },

    #[error("router error: {0}")]
    Router(#[from] barq_router::RouterError),
}
