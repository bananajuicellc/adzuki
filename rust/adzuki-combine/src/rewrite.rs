use crate::{
    ClearingTx, CombineKind, DirectTx, PendingTx, PotentialErrorTx, RenderedErrorFix,
    RenderedLinkPair, is_venmo_clearing, is_venmo_related, is_venmo_transient,
};
use adzuki_edit::{EditBatch, FileModification, add_link_to_transaction};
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
    let indent = detect_body_indent(&lines);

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

/// Render both transactions for fixing a duplicate-posting error while keeping
/// them as two separate transactions:
/// - Appends `^<link>` to both transaction headers (idempotently, preserving
///   tags, comments, and line endings).
/// - Leaves the first (transient) transaction's metadata and postings intact.
/// - On the second (direct) transaction:
///   - Keeps existing metadata (such as `expense-date:`).
///   - Adds (or updates) `venmo-description: "<first tx description>"` when
///     either transaction is Venmo-related and the first transaction has a
///     non-empty description.
///   - Replaces the duplicated counterpart account posting with the first
///     transaction's transient (`Pending*` / `Outstanding*`) account,
///     preserving column alignment.
pub fn render_error_fix(
    error_tx: &PotentialErrorTx,
    direct_tx: &DirectTx,
    link: &str,
) -> RenderedErrorFix {
    let transient_tx = add_link_to_transaction(&error_tx.raw_text, link);

    let linked_direct = add_link_to_transaction(&direct_tx.raw_text, link);
    let eol = if linked_direct.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut lines: Vec<String> = linked_direct
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();

    if lines.is_empty() {
        return RenderedErrorFix {
            link: link.to_string(),
            transient_tx,
            fixed_direct_tx: linked_direct,
            added_venmo_description: false,
        };
    }

    let indent = detect_body_indent(&lines);

    // Compute line indices from the original raw_text (adding ^link to line 0
    // does not change any newline positions).
    let duplicate_account = direct_tx.duplicate_account_for(error_tx.kind);
    let duplicate_line_idx = byte_offset_to_line_index(
        &direct_tx.raw_text,
        direct_tx.duplicate_posting_rel_offset_for(error_tx.kind),
    );
    let first_posting_line_idx =
        byte_offset_to_line_index(&direct_tx.raw_text, direct_tx.first_posting_rel_offset)
            .unwrap_or(lines.len());

    // 1. Replace the duplicated counterpart account with the transient account.
    if let Some(idx) = duplicate_line_idx
        && let Some(line) = lines.get_mut(idx)
    {
        *line = replace_account_preserving_alignment(
            line,
            duplicate_account,
            &error_tx.transient_account,
        );
    } else {
        for line in lines.iter_mut().skip(1) {
            if contains_account_token(line, duplicate_account) {
                *line = replace_account_preserving_alignment(
                    line,
                    duplicate_account,
                    &error_tx.transient_account,
                );
                break;
            }
        }
    }

    // 2. When Venmo-related, insert or update `venmo-description: "..."` after
    //    existing transaction metadata (preserving `expense-date:` etc.).
    let mut added_venmo_description = false;
    if is_venmo_related(error_tx, direct_tx)
        && let Some(description) = error_tx.description()
    {
        let formatted_value = MetaValue::String(description).to_string();
        let desc_line = format!("{indent}venmo-description: {formatted_value}");
        let meta_end = first_posting_line_idx.min(lines.len());

        let mut existing_desc_idx = None;
        let mut last_meta_idx = None;
        for (idx, line) in lines.iter().enumerate().take(meta_end).skip(1) {
            let trimmed = line.trim_start();
            if trimmed.starts_with("venmo-description:") {
                existing_desc_idx = Some(idx);
            }
            if is_metadata_line(trimmed) {
                last_meta_idx = Some(idx);
            }
        }

        if let Some(idx) = existing_desc_idx {
            lines[idx] = desc_line;
        } else if let Some(idx) = last_meta_idx {
            lines.insert(idx + 1, desc_line);
        } else {
            lines.insert(1, desc_line);
        }
        added_venmo_description = true;
    }

    RenderedErrorFix {
        link: link.to_string(),
        transient_tx,
        fixed_direct_tx: lines.join(eol),
        added_venmo_description,
    }
}

/// Render both transactions for linking a non-combinable transient transaction
/// (e.g. a Venmo payment or asset-to-asset transfer) with its clearing
/// transaction while keeping both transactions separate:
/// - Appends `^<link>` to both transaction headers.
/// - Leaves all postings untouched.
/// - Copies `expense-date:` onto the clearing transaction if present on the
///   transient transaction and missing from the clearing transaction.
/// - Adds (or updates) `venmo-description: "<first tx description>"` on the
///   clearing transaction when either transaction is Venmo-related.
pub fn render_link_pair(
    transient_tx: &PotentialErrorTx,
    clearing_tx: &ClearingTx,
    link: &str,
) -> RenderedLinkPair {
    let linked_transient = add_link_to_transaction(&transient_tx.raw_text, link);

    let linked_clearing_raw = add_link_to_transaction(&clearing_tx.raw_text, link);
    let eol = if linked_clearing_raw.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut lines: Vec<String> = linked_clearing_raw
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();

    if lines.is_empty() {
        return RenderedLinkPair {
            link: link.to_string(),
            transient_tx: linked_transient,
            linked_clearing_tx: linked_clearing_raw,
            added_venmo_description: false,
        };
    }

    let indent = detect_body_indent(&lines);
    let mut meta_end =
        byte_offset_to_line_index(&clearing_tx.raw_text, clearing_tx.first_posting_rel_offset)
            .unwrap_or(lines.len())
            .min(lines.len());

    // 1. Copy `expense-date:` onto the clearing transaction if the transient
    //    transaction has one and the clearing transaction does not.
    if let Some(expense_date) = transient_tx.expense_date {
        let mut has_expense_date = false;
        let mut last_meta_idx = None;
        for (idx, line) in lines.iter().enumerate().take(meta_end).skip(1) {
            let trimmed = line.trim_start();
            if trimmed.starts_with("expense-date:") {
                has_expense_date = true;
            }
            if is_metadata_line(trimmed) {
                last_meta_idx = Some(idx);
            }
        }
        if !has_expense_date {
            let expense_line = format!("{indent}expense-date: {expense_date}");
            let insert_at = last_meta_idx.map_or(1, |idx| idx + 1);
            lines.insert(insert_at, expense_line);
            meta_end += 1;
        }
    }

    // 2. When Venmo-related, insert or update `venmo-description: "..."`.
    let mut added_venmo_description = false;
    if (is_venmo_transient(transient_tx) || is_venmo_clearing(clearing_tx))
        && let Some(description) = transient_tx.description()
    {
        let formatted_value = MetaValue::String(description).to_string();
        let desc_line = format!("{indent}venmo-description: {formatted_value}");

        let mut existing_desc_idx = None;
        let mut last_meta_idx = None;
        for (idx, line) in lines.iter().enumerate().take(meta_end.min(lines.len())).skip(1) {
            let trimmed = line.trim_start();
            if trimmed.starts_with("venmo-description:") {
                existing_desc_idx = Some(idx);
            }
            if is_metadata_line(trimmed) {
                last_meta_idx = Some(idx);
            }
        }

        if let Some(idx) = existing_desc_idx {
            lines[idx] = desc_line;
        } else if let Some(idx) = last_meta_idx {
            lines.insert(idx + 1, desc_line);
        } else {
            lines.insert(1, desc_line);
        }
        added_venmo_description = true;
    }

    RenderedLinkPair {
        link: link.to_string(),
        transient_tx: linked_transient,
        linked_clearing_tx: lines.join(eol),
        added_venmo_description,
    }
}

/// Build validated file modifications for a set of `(primary, clearing)` combine
/// pairs, `(error_tx, direct_tx, link)` error-fix triples, and
/// `(transient_tx, clearing_tx, link)` separate-link triples.
pub fn build_file_modifications(
    pairs: &[(&PendingTx, &ClearingTx)],
    fixes: &[(&PotentialErrorTx, &DirectTx, &str)],
    links: &[(&PotentialErrorTx, &ClearingTx, &str)],
    file_sources: &HashMap<usize, (PathBuf, String)>,
) -> Result<Vec<FileModification>> {
    let mut batch = EditBatch::new();

    for &(primary, clearing) in pairs {
        let replacement = render_combined_transaction(primary, clearing);
        batch.replace_directive(&primary.location, replacement, file_sources)?;
        batch.delete_directive(&clearing.location, file_sources)?;
    }

    for &(error_tx, direct_tx, link) in fixes {
        let rendered = render_error_fix(error_tx, direct_tx, link);
        batch.replace_directive(&error_tx.location, rendered.transient_tx, file_sources)?;
        batch.replace_directive(&direct_tx.location, rendered.fixed_direct_tx, file_sources)?;
    }

    for &(transient_tx, clearing_tx, link) in links {
        let rendered = render_link_pair(transient_tx, clearing_tx, link);
        batch.replace_directive(&transient_tx.location, rendered.transient_tx, file_sources)?;
        batch.replace_directive(
            &clearing_tx.location,
            rendered.linked_clearing_tx,
            file_sources,
        )?;
    }

    batch.build_modifications(file_sources)
}

fn detect_body_indent(lines: &[String]) -> String {
    lines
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
        .unwrap_or_else(|| "  ".to_string())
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
