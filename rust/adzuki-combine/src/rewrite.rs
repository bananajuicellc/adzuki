use crate::{ClearingTx, CombineKind, PendingTx};
use adzuki_edit::{EditBatch, FileModification};
use anyhow::Result;
use rustledger_core::MetaValue;
use std::collections::HashMap;
use std::path::PathBuf;

/// Render the combined transaction text for a pending/outstanding transaction
/// merged with its clearing transaction.
///
/// Preserves the primary transaction's indentation, line endings, tags, links,
/// comments, existing metadata, and column alignment:
/// - Updates the transaction date on the header line to the clearing/posted date
///   so monthly asset balance assertions match bank statements.
/// - Inserts (or updates) `donation-date: <primary.date>` (for pending income)
///   or `expense-date: <primary.date>` (for outstanding payments) right after
///   `deposit-date:` (or after existing transaction metadata / header if absent).
/// - Inserts (or updates) `bank-description: "<description>"` immediately after
///   that date metadata whenever the clearing transaction has a non-empty description.
/// - Replaces the transient account (`Pending*` or `Outstanding*`) on the
///   primary posting line with the clearing transaction's cleared account.
pub fn render_combined_transaction(primary: &PendingTx, clearing: &ClearingTx) -> String {
    let eol = if primary.raw_text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut lines: Vec<String> = primary
        .raw_text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();

    if lines.is_empty() {
        return primary.raw_text.clone();
    }

    // 0. Replace the header transaction date with the clearing (posted) date.
    let old_date = primary.date.to_string();
    let new_date = clearing.date.to_string();
    if let Some(rest) = lines[0].strip_prefix(&old_date) {
        lines[0] = format!("{new_date}{rest}");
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

    // Locate the 0-based line index of the transient posting and first posting within raw_text.
    let transient_line_idx =
        byte_offset_to_line_index(&primary.raw_text, primary.transient_posting_rel_offset);
    let first_posting_line_idx =
        byte_offset_to_line_index(&primary.raw_text, primary.first_posting_rel_offset)
            .unwrap_or(lines.len());

    // 1. Replace the transient account with the cleared account on the transient posting line.
    if let Some(idx) = transient_line_idx
        && let Some(line) = lines.get_mut(idx)
    {
        *line = replace_account_preserving_alignment(
            line,
            &primary.transient_account,
            &clearing.cleared_account,
        );
    } else {
        // Fallback: replace on the first posting line containing the transient account.
        for line in lines.iter_mut().skip(1) {
            if contains_account_token(line, &primary.transient_account) {
                *line = replace_account_preserving_alignment(
                    line,
                    &primary.transient_account,
                    &clearing.cleared_account,
                );
                break;
            }
        }
    }

    // 2. Insert or update `donation-date:` / `expense-date:` with the original transaction date.
    let original_date_key = match primary.kind {
        CombineKind::PendingIncome => "donation-date",
        CombineKind::OutstandingPayment => "expense-date",
    };
    let original_date_prefix = format!("{original_date_key}:");
    let original_date_line = format!("{indent}{original_date_key}: {}", primary.date);
    let mut meta_end = first_posting_line_idx.min(lines.len());

    let mut existing_date_idx = None;
    let mut deposit_date_idx = None;
    let mut last_meta_idx = None;

    for (idx, line) in lines.iter().enumerate().take(meta_end).skip(1) {
        let trimmed = line.trim_start();
        if trimmed.starts_with(&original_date_prefix) {
            existing_date_idx = Some(idx);
        }
        if trimmed.starts_with("deposit-date:") {
            deposit_date_idx = Some(idx);
        }
        if is_metadata_line(trimmed) {
            last_meta_idx = Some(idx);
        }
    }

    let inserted_date_idx = if let Some(idx) = existing_date_idx {
        lines[idx] = original_date_line;
        idx
    } else if let Some(idx) = deposit_date_idx {
        lines.insert(idx + 1, original_date_line);
        meta_end += 1;
        idx + 1
    } else if let Some(idx) = last_meta_idx {
        lines.insert(idx + 1, original_date_line);
        meta_end += 1;
        idx + 1
    } else {
        lines.insert(1, original_date_line);
        meta_end += 1;
        1
    };

    // 3. Insert or update `bank-description: "..."` when clearing has a description.
    if let Some(description) = clearing.bank_description() {
        let formatted_value = MetaValue::String(description).to_string();
        let desc_line = format!("{indent}bank-description: {formatted_value}");
        let existing_desc_idx = lines
            .iter()
            .enumerate()
            .take(meta_end.min(lines.len()))
            .skip(1)
            .find_map(|(idx, line)| {
                if line.trim_start().starts_with("bank-description:") {
                    Some(idx)
                } else {
                    None
                }
            });

        if let Some(idx) = existing_desc_idx {
            lines[idx] = desc_line;
        } else {
            lines.insert(inserted_date_idx + 1, desc_line);
        }
    }

    lines.join(eol)
}

/// Build validated file modifications for a set of `(primary, clearing)` pairs.
pub fn build_file_modifications(
    pairs: &[(&PendingTx, &ClearingTx)],
    file_sources: &HashMap<usize, (PathBuf, String)>,
) -> Result<Vec<FileModification>> {
    let mut batch = EditBatch::new();

    for &(primary, clearing) in pairs {
        let replacement = render_combined_transaction(primary, clearing);
        batch.replace_directive(&primary.location, replacement, file_sources)?;
        batch.delete_directive(&clearing.location, file_sources)?;
    }

    batch.build_modifications(file_sources)
}

fn byte_offset_to_line_index(text: &str, rel_offset: Option<usize>) -> Option<usize> {
    let offset = rel_offset?;
    if offset > text.len() {
        return None;
    }
    Some(text.as_bytes()[..offset].iter().filter(|&&b| b == b'\n').count())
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
