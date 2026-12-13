use crate::error::HarnessError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EditIntent {
    SymbolRename,
    LocalizedPatch,
    LargeRefactor,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EditRoute {
    LspRename,
    Hashline,
    StructureAwareDiff,
    FastApply,
}

pub fn select_edit_route(
    intent: EditIntent,
    estimated_tokens: usize,
    file_lines: usize,
) -> EditRoute {
    match intent {
        EditIntent::SymbolRename => EditRoute::LspRename,
        EditIntent::LargeRefactor => {
            if file_lines >= 500 || estimated_tokens >= 600 {
                EditRoute::FastApply
            } else {
                EditRoute::StructureAwareDiff
            }
        }
        EditIntent::LocalizedPatch => {
            if estimated_tokens < 300 && file_lines < 500 {
                EditRoute::Hashline
            } else {
                EditRoute::StructureAwareDiff
            }
        }
    }
}

pub fn line_hash(line_content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(line_content.as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..4].to_string()
}

pub fn render_hashlines(source: &str) -> String {
    source
        .lines()
        .enumerate()
        .map(|(index, line)| format!("{}:{}|{}", index + 1, line_hash(line), line))
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HashlineOp {
    Replace {
        line: usize,
        expected_hash: String,
        new_content: String,
    },
    Delete {
        line: usize,
        expected_hash: String,
    },
    InsertAfter {
        line: usize,
        expected_hash: String,
        new_lines: Vec<String>,
    },
}

/// Applies anchored Hashline operations atomically: all line numbers and content hashes are
/// validated before any mutation occurs.
pub fn apply_hashline_edits(source: &str, ops: &[HashlineOp]) -> Result<String, HarnessError> {
    let had_trailing_newline = source.ends_with('\n');
    let mut lines: Vec<String> = source.lines().map(ToString::to_string).collect();

    // Pre-validate every anchor before mutating so stale edits never leave partial changes.
    for op in ops {
        let (line, expected_hash) = match op {
            HashlineOp::Replace {
                line,
                expected_hash,
                ..
            }
            | HashlineOp::Delete {
                line,
                expected_hash,
            }
            | HashlineOp::InsertAfter {
                line,
                expected_hash,
                ..
            } => (*line, expected_hash),
        };
        if line == 0 || line > lines.len() {
            return Err(HarnessError::LineOutOfBounds {
                line,
                max_line: lines.len(),
            });
        }
        let actual = line_hash(&lines[line - 1]);
        if actual != *expected_hash {
            return Err(HarnessError::HashMismatch {
                line,
                expected: expected_hash.clone(),
                actual,
            });
        }
    }

    // Apply in descending line order so earlier line indices remain stable.
    let mut indexed_ops: Vec<(usize, &HashlineOp)> = ops
        .iter()
        .map(|op| {
            let line = match op {
                HashlineOp::Replace { line, .. }
                | HashlineOp::Delete { line, .. }
                | HashlineOp::InsertAfter { line, .. } => *line,
            };
            (line, op)
        })
        .collect();
    indexed_ops.sort_by_key(|left| std::cmp::Reverse(left.0));

    for (_, op) in indexed_ops {
        match op {
            HashlineOp::Replace {
                line, new_content, ..
            } => {
                lines[line - 1] = new_content.clone();
            }
            HashlineOp::Delete { line, .. } => {
                lines.remove(line - 1);
            }
            HashlineOp::InsertAfter {
                line, new_lines, ..
            } => {
                let insert_at = *line;
                for (offset, new_line) in new_lines.iter().enumerate() {
                    lines.insert(insert_at + offset, new_line.clone());
                }
            }
        }
    }

    let mut result = lines.join("\n");
    if had_trailing_newline && !result.is_empty() {
        result.push('\n');
    }
    Ok(result)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspTextEdit {
    pub range: LspRange,
    #[serde(rename = "newText", alias = "new_text")]
    pub new_text: String,
}

fn compute_line_spans(source: &str) -> Vec<(usize, usize)> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in source.char_indices() {
        if ch == '\n' {
            let content_end = if idx > start && source.as_bytes()[idx - 1] == b'\r' {
                idx - 1
            } else {
                idx
            };
            lines.push((start, content_end));
            start = idx + 1;
        }
    }
    lines.push((start, source.len()));
    lines
}

fn lsp_position_to_byte_offset(
    source: &str,
    line_spans: &[(usize, usize)],
    pos: LspPosition,
    range: LspRange,
) -> Result<usize, HarnessError> {
    let line_idx = pos.line as usize;
    let Some(&(line_start, content_end)) = line_spans.get(line_idx) else {
        return Err(HarnessError::LspPositionOutOfBounds {
            line: pos.line,
            character: pos.character,
            max_line: line_spans.len().saturating_sub(1),
            max_utf16_col: 0,
        });
    };

    let line_text = &source[line_start..content_end];
    let mut utf16_col: u32 = 0;

    for (byte_offset, ch) in line_text.char_indices() {
        if utf16_col == pos.character {
            return Ok(line_start + byte_offset);
        }
        let next_col = utf16_col + ch.len_utf16() as u32;
        if pos.character < next_col {
            return Err(HarnessError::InvalidLspEditRange {
                start_line: range.start.line,
                start_character: range.start.character,
                end_line: range.end.line,
                end_character: range.end.character,
                reason: format!(
                    "character offset {} lands inside a UTF-16 surrogate pair",
                    pos.character
                ),
            });
        }
        utf16_col = next_col;
    }

    if utf16_col == pos.character {
        return Ok(content_end);
    }

    Err(HarnessError::LspPositionOutOfBounds {
        line: pos.line,
        character: pos.character,
        max_line: line_spans.len().saturating_sub(1),
        max_utf16_col: utf16_col as usize,
    })
}

/// Applies LSP `TextEdit` items atomically after validating ranges, UTF-16 offsets, bounds, and
/// non-overlap, sorting in reverse document order so earlier byte offsets remain exact.
pub fn apply_lsp_text_edits(source: &str, edits: &[LspTextEdit]) -> Result<String, HarnessError> {
    if edits.is_empty() {
        return Ok(source.to_string());
    }

    let line_spans = compute_line_spans(source);
    let mut resolved = Vec::with_capacity(edits.len());

    for edit in edits {
        if edit.range.start > edit.range.end {
            return Err(HarnessError::InvalidLspEditRange {
                start_line: edit.range.start.line,
                start_character: edit.range.start.character,
                end_line: edit.range.end.line,
                end_character: edit.range.end.character,
                reason: "range start is greater than range end".to_string(),
            });
        }
        let start_byte =
            lsp_position_to_byte_offset(source, &line_spans, edit.range.start, edit.range)?;
        let end_byte =
            lsp_position_to_byte_offset(source, &line_spans, edit.range.end, edit.range)?;
        resolved.push((start_byte, end_byte, edit.range, edit.new_text.as_str()));
    }

    // Check overlaps in ascending document order before applying any edits.
    resolved.sort_by_key(|item| (item.0, item.1));
    for pair in resolved.windows(2) {
        let prev = pair[0];
        let curr = pair[1];
        let overlaps = prev.1 > curr.0 || (prev.0 == curr.0 && prev.1 == curr.1);
        if overlaps {
            return Err(HarnessError::OverlappingLspEdits {
                first_line: prev.2.start.line,
                first_character: prev.2.start.character,
                second_line: curr.2.start.line,
                second_character: curr.2.start.character,
            });
        }
    }

    // Apply in reverse document order.
    resolved.reverse();
    let mut result = source.to_string();
    for (start_byte, end_byte, _, new_text) in resolved {
        result.replace_range(start_byte..end_byte, new_text);
    }
    Ok(result)
}
