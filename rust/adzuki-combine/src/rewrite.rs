use crate::{ClearingTx, PendingDonorTx};
use anyhow::{Result, bail};
use rustledger_core::Span;
use std::collections::HashMap;
use std::path::PathBuf;

/// A byte-range replacement within a single source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
    /// If true, this edit's blank-line cleanup bounds may be relaxed back to
    /// `core_start..core_end` if adjacent edits would otherwise touch.
    core_start: usize,
    core_end: usize,
}

/// A planned file modification ready for validation and writing.
#[derive(Debug, Clone)]
pub struct FileModification {
    pub path: PathBuf,
    pub original: String,
    pub updated: String,
}

/// Trim trailing `\r` and `\n` characters from a span so edits stay strictly
/// within the directive's own text lines.
pub fn trimmed_span(source: &str, span: Span) -> Span {
    let mut end = span.end.min(source.len());
    let bytes = source.as_bytes();
    while end > span.start && matches!(bytes[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    Span::new(span.start, end)
}

/// Render the combined transaction text for a donor transaction merged with a
/// clearing transaction.
///
/// Preserves the donor transaction's indentation, line endings, tags, links,
/// comments, existing metadata, and column alignment:
/// - Inserts `posted-date: <clearing.date>` immediately after `deposit-date:`
///   (or after existing transaction metadata / header if `deposit-date:` is absent,
///   or updates `posted-date:` in place if already present).
/// - Replaces the pending account on the donor's pending posting line with the
///   clearing transaction's cleared account.
pub fn render_combined_transaction(donor: &PendingDonorTx, clearing: &ClearingTx) -> String {
    let eol = if donor.raw_text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut lines: Vec<String> = donor
        .raw_text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();

    if lines.is_empty() {
        return donor.raw_text.clone();
    }

    // Determine indentation from the first non-empty body line (fallback to 2 spaces).
    let indent = lines
        .iter()
        .skip(1)
        .find_map(|line| {
            let trimmed = line.trim_start();
            if trimmed.is_empty() {
                None
            } else {
                let ws_len = line.len() - trimmed.len();
                if ws_len > 0 {
                    Some(line[..ws_len].to_string())
                } else {
                    None
                }
            }
        })
        .unwrap_or_else(|| "  ".to_string());

    // Locate the 0-based line index of the pending posting and first posting within raw_text.
    let pending_line_idx =
        byte_offset_to_line_index(&donor.raw_text, donor.pending_posting_rel_offset);
    let first_posting_line_idx =
        byte_offset_to_line_index(&donor.raw_text, donor.first_posting_rel_offset)
            .unwrap_or(lines.len());

    // 1. Replace the pending account with the cleared account on the pending posting line.
    if let Some(idx) = pending_line_idx
        && let Some(line) = lines.get_mut(idx)
    {
        *line = replace_account_preserving_alignment(
            line,
            &donor.pending_account,
            &clearing.cleared_account,
        );
    } else {
        // Fallback: replace on the first posting line containing the pending account.
        for line in lines.iter_mut().skip(1) {
            if contains_account_token(line, &donor.pending_account) {
                *line = replace_account_preserving_alignment(
                    line,
                    &donor.pending_account,
                    &clearing.cleared_account,
                );
                break;
            }
        }
    }

    // 2. Insert or update `posted-date: YYYY-MM-DD` in the transaction-level metadata block.
    let posted_line = format!("{indent}posted-date: {}", clearing.date);
    let meta_end = first_posting_line_idx.min(lines.len());

    let mut existing_posted_idx = None;
    let mut deposit_date_idx = None;
    let mut last_meta_idx = None;

    for (idx, line) in lines.iter().enumerate().take(meta_end).skip(1) {
        let trimmed = line.trim_start();
        if trimmed.starts_with("posted-date:") {
            existing_posted_idx = Some(idx);
        }
        if trimmed.starts_with("deposit-date:") {
            deposit_date_idx = Some(idx);
        }
        if is_metadata_line(trimmed) {
            last_meta_idx = Some(idx);
        }
    }

    if let Some(idx) = existing_posted_idx {
        lines[idx] = posted_line;
    } else if let Some(idx) = deposit_date_idx {
        lines.insert(idx + 1, posted_line);
    } else if let Some(idx) = last_meta_idx {
        lines.insert(idx + 1, posted_line);
    } else {
        lines.insert(1, posted_line);
    }

    lines.join(eol)
}

fn byte_offset_to_line_index(text: &str, rel_offset: Option<usize>) -> Option<usize> {
    let offset = rel_offset?;
    if offset > text.len() {
        return None;
    }
    Some(text[..offset].bytes().filter(|&b| b == b'\n').count())
}

fn is_metadata_line(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.starts_with(';') {
        return false;
    }
    // Beancount metadata keys start with a lowercase ASCII letter and contain
    // letters, digits, hyphens, or underscores followed by ':'.
    let Some(colon_pos) = trimmed.find(':') else {
        return false;
    };
    let key = &trimmed[..colon_pos];
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn contains_account_token(line: &str, account: &str) -> bool {
    find_account_token(line, account).is_some()
}

fn find_account_token(line: &str, account: &str) -> Option<(usize, usize)> {
    let mut search_from = 0;
    while let Some(pos) = line[search_from..].find(account) {
        let start = search_from + pos;
        let end = start + account.len();
        let before_ok = start == 0 || line[..start].ends_with(|c: char| c.is_whitespace());
        let after_ok = end == line.len() || line[end..].starts_with(|c: char| c.is_whitespace());
        if before_ok && after_ok {
            return Some((start, end));
        }
        search_from = end;
    }
    None
}

fn replace_account_preserving_alignment(line: &str, old_account: &str, new_account: &str) -> String {
    let Some((start, end)) = find_account_token(line, old_account) else {
        return line.to_string();
    };

    let prefix = &line[..start];
    let rest = &line[end..];

    // Count ASCII spaces immediately following the account name.
    let space_count = rest.bytes().take_while(|&b| b == b' ').count();
    let after_spaces = &rest[space_count..];

    // If there are >= 2 spaces followed by content (column-aligned posting),
    // adjust spaces to preserve column alignment.
    let new_spaces = if space_count >= 2 && !after_spaces.is_empty() {
        let old_chars = old_account.chars().count() as isize;
        let new_chars = new_account.chars().count() as isize;
        let adjusted = (space_count as isize + (old_chars - new_chars)).max(2) as usize;
        " ".repeat(adjusted)
    } else {
        " ".repeat(space_count)
    };

    format!("{prefix}{new_account}{new_spaces}{after_spaces}")
}

/// Compute the byte range to delete a directive from `source`, including its
/// full lines and at most one adjacent blank line to prevent double blank lines.
fn compute_delete_edit(source: &str, span: Span) -> TextEdit {
    let bytes = source.as_bytes();
    let trimmed = trimmed_span(source, span);

    // Expand start backwards to the beginning of the first line.
    let mut core_start = trimmed.start;
    while core_start > 0 && bytes[core_start - 1] != b'\n' {
        core_start -= 1;
    }

    // Expand end forwards past the newline ending the last line.
    let mut core_end = trimmed.end;
    while core_end < bytes.len() && bytes[core_end] != b'\n' {
        core_end += 1;
    }
    if core_end < bytes.len() && bytes[core_end] == b'\n' {
        core_end += 1;
    }

    let mut start = core_start;
    let mut end = core_end;

    // If a blank line immediately follows, consume that single blank line so
    // surrounding transactions stay separated by one blank line.
    if let Some(after_blank) = consume_one_blank_line_forward(source, end) {
        end = after_blank;
    } else if end == source.len() {
        // At EOF with no trailing blank line: if preceded by a blank line,
        // consume that single preceding blank line so the file doesn't end
        // with a dangling extra blank line.
        if let Some(before_blank) = consume_one_blank_line_backward(source, start) {
            start = before_blank;
        }
    }

    TextEdit {
        start,
        end,
        replacement: String::new(),
        core_start,
        core_end,
    }
}

fn consume_one_blank_line_forward(source: &str, pos: usize) -> Option<usize> {
    if pos >= source.len() {
        return None;
    }
    let rest = &source[pos..];
    let line_end_rel = rest.find('\n').map_or(rest.len(), |i| i + 1);
    let line = &rest[..line_end_rel];
    if line.trim().is_empty() {
        Some(pos + line_end_rel)
    } else {
        None
    }
}

fn consume_one_blank_line_backward(source: &str, pos: usize) -> Option<usize> {
    if pos == 0 {
        return None;
    }
    let bytes = source.as_bytes();
    // `pos` is at the start of a line, so `pos - 1` must be `\n`.
    if bytes[pos - 1] != b'\n' {
        return None;
    }
    let mut line_start = pos - 1;
    while line_start > 0 && bytes[line_start - 1] != b'\n' {
        line_start -= 1;
    }
    let prev_line = &source[line_start..pos];
    if prev_line.trim().is_empty() {
        Some(line_start)
    } else {
        None
    }
}

/// Build validated file modifications for a set of `(donor, clearing)` pairs.
///
/// Validates that:
/// - No two edits overlap within any file.
/// - Every modified file still parses with zero Beancount syntax errors.
pub fn build_file_modifications(
    pairs: &[(&PendingDonorTx, &ClearingTx)],
    file_sources: &HashMap<usize, (PathBuf, String)>,
) -> Result<Vec<FileModification>> {
    let mut edits_by_file: HashMap<usize, Vec<TextEdit>> = HashMap::new();

    for &(donor, clearing) in pairs {
        let (_, donor_source) = file_sources
            .get(&donor.location.file_id)
            .ok_or_else(|| anyhow::anyhow!("Missing source for file id {}", donor.location.file_id))?;
        let donor_span = trimmed_span(donor_source, donor.location.span);
        let replacement = render_combined_transaction(donor, clearing);
        edits_by_file
            .entry(donor.location.file_id)
            .or_default()
            .push(TextEdit {
                start: donor_span.start,
                end: donor_span.end,
                replacement,
                core_start: donor_span.start,
                core_end: donor_span.end,
            });

        let (_, clearing_source) = file_sources
            .get(&clearing.location.file_id)
            .ok_or_else(|| {
                anyhow::anyhow!("Missing source for file id {}", clearing.location.file_id)
            })?;
        let delete_edit = compute_delete_edit(clearing_source, clearing.location.span);
        edits_by_file
            .entry(clearing.location.file_id)
            .or_default()
            .push(delete_edit);
    }

    let mut file_ids: Vec<usize> = edits_by_file.keys().copied().collect();
    file_ids.sort_unstable();

    let mut modifications = Vec::with_capacity(file_ids.len());
    for file_id in file_ids {
        let (path, original) = file_sources
            .get(&file_id)
            .ok_or_else(|| anyhow::anyhow!("Missing source for file id {file_id}"))?;
        let mut edits = edits_by_file.remove(&file_id).unwrap_or_default();
        let updated = apply_edits(original, &mut edits)?;

        // Verify the rewritten file parses cleanly before allowing disk writes.
        let parse_result = rustledger_parser::parse_without_occurrences(&updated);
        if !parse_result.errors.is_empty() {
            bail!(
                "Rewritten file {} produced {} parse error(s): {:?}",
                path.display(),
                parse_result.errors.len(),
                parse_result.errors[0]
            );
        }

        modifications.push(FileModification {
            path: path.clone(),
            original: original.clone(),
            updated,
        });
    }

    Ok(modifications)
}

/// Apply a set of edits to `source`, relaxing optional blank-line cleanup if
/// adjacent edits touch, and erroring if core ranges overlap.
fn apply_edits(source: &str, edits: &mut [TextEdit]) -> Result<String> {
    edits.sort_by_key(|e| (e.core_start, e.core_end));

    // Resolve any boundary overlap caused solely by optional blank-line cleanup.
    for i in 1..edits.len() {
        if edits[i - 1].end > edits[i].start {
            // Relax trailing blank-line consumption on the earlier edit first.
            if edits[i - 1].end > edits[i - 1].core_end {
                edits[i - 1].end = edits[i - 1].core_end;
            }
        }
        if edits[i - 1].end > edits[i].start {
            // Relax leading blank-line consumption on the later edit.
            if edits[i].start < edits[i].core_start {
                edits[i].start = edits[i].core_start;
            }
        }
        if edits[i - 1].end > edits[i].start {
            bail!(
                "Overlapping edits detected: {}..{} and {}..{}",
                edits[i - 1].start,
                edits[i - 1].end,
                edits[i].start,
                edits[i].end
            );
        }
    }

    let mut out = source.to_string();
    for edit in edits.iter().rev() {
        out.replace_range(edit.start..edit.end, &edit.replacement);
    }
    Ok(out)
}
