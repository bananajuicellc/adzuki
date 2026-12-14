use crate::ledger::SourceLocation;
use anyhow::{Result, bail};
use rustledger_core::Span;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

/// A byte-range replacement within a single source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
    /// Inner non-optional range of the edit. When an edit includes optional
    /// surrounding blank-line cleanup, bounds may relax back toward
    /// `core_start..core_end` if adjacent edits would otherwise touch.
    core_start: usize,
    core_end: usize,
}

impl TextEdit {
    /// Replace an exact byte span with `replacement`.
    pub fn replace(span: Span, replacement: String) -> Self {
        Self {
            start: span.start,
            end: span.end,
            replacement,
            core_start: span.start,
            core_end: span.end,
        }
    }

    /// Replace a directive's trimmed byte span (excluding trailing line endings)
    /// with `replacement`.
    pub fn replace_trimmed(source: &str, span: Span, replacement: String) -> Self {
        let trimmed = trimmed_span(source, span);
        Self::replace(trimmed, replacement)
    }

    /// Compute the byte range to delete a directive from `source`, including its
    /// full lines and at most one adjacent blank line to prevent double blank lines.
    pub fn delete_directive(source: &str, span: Span) -> Self {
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
        // surrounding directives stay separated by one blank line.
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

        Self {
            start,
            end,
            replacement: String::new(),
            core_start,
            core_end,
        }
    }
}

/// A planned, syntax-validated file modification ready for writing to disk.
#[derive(Debug, Clone)]
pub struct FileModification {
    pub path: PathBuf,
    pub original: String,
    pub updated: String,
}

/// A batch of edits spanning one or more Beancount source files.
#[derive(Debug, Default)]
pub struct EditBatch {
    edits_by_file: HashMap<usize, Vec<TextEdit>>,
}

impl EditBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.edits_by_file.values().all(Vec::is_empty)
    }

    pub fn push(&mut self, file_id: usize, edit: TextEdit) {
        self.edits_by_file.entry(file_id).or_default().push(edit);
    }

    /// Queue a replacement for the directive at `location`.
    pub fn replace_directive(
        &mut self,
        location: &SourceLocation,
        replacement: String,
        file_sources: &HashMap<usize, (PathBuf, String)>,
    ) -> Result<()> {
        let (_, source) = file_sources
            .get(&location.file_id)
            .ok_or_else(|| anyhow::anyhow!("Missing source for file id {}", location.file_id))?;
        let edit = TextEdit::replace_trimmed(source, location.span, replacement);
        self.push(location.file_id, edit);
        Ok(())
    }

    /// Queue a deletion for the directive at `location`.
    pub fn delete_directive(
        &mut self,
        location: &SourceLocation,
        file_sources: &HashMap<usize, (PathBuf, String)>,
    ) -> Result<()> {
        let (_, source) = file_sources
            .get(&location.file_id)
            .ok_or_else(|| anyhow::anyhow!("Missing source for file id {}", location.file_id))?;
        let edit = TextEdit::delete_directive(source, location.span);
        self.push(location.file_id, edit);
        Ok(())
    }

    /// Apply all queued edits in memory and validate that:
    /// - No two edits overlap within any file.
    /// - Every modified file still parses with zero Beancount syntax errors.
    pub fn build_modifications(
        &self,
        file_sources: &HashMap<usize, (PathBuf, String)>,
    ) -> Result<Vec<FileModification>> {
        let mut file_ids: Vec<usize> = self
            .edits_by_file
            .iter()
            .filter_map(|(&id, edits)| if edits.is_empty() { None } else { Some(id) })
            .collect();
        file_ids.sort_unstable();

        let mut modifications = Vec::with_capacity(file_ids.len());
        for file_id in file_ids {
            let (path, original) = file_sources
                .get(&file_id)
                .ok_or_else(|| anyhow::anyhow!("Missing source for file id {file_id}"))?;
            let mut edits = self.edits_by_file[&file_id].clone();
            let updated = apply_edits(original, &mut edits)?;

            // Verify the rewritten file parses cleanly before allowing disk writes.
            let parse_result = rustledger_parser::parse_without_occurrences(&updated);
            if let Some(first_error) = parse_result.errors.first() {
                bail!(
                    "Rewritten file {} produced {} parse error(s): {:?}",
                    path.display(),
                    parse_result.errors.len(),
                    first_error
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
}

/// Write a slice of validated `FileModification`s to disk and return the modified file paths.
pub fn write_modifications(modifications: &[FileModification]) -> Result<Vec<PathBuf>> {
    let mut modified_files = Vec::with_capacity(modifications.len());
    for modification in modifications {
        fs::write(&modification.path, &modification.updated)?;
        modified_files.push(modification.path.clone());
    }
    Ok(modified_files)
}

/// Trim trailing `\r`, `\n`, blank lines, and trailing unindented (`;`) comment
/// lines from a directive span so edits stay strictly within the directive's own
/// text lines (preserving following section comments).
pub fn trimmed_span(source: &str, span: Span) -> Span {
    let mut end = span.end.min(source.len());
    let bytes = source.as_bytes();

    loop {
        while end > span.start && matches!(bytes[end - 1], b'\n' | b'\r') {
            end -= 1;
        }
        let mut line_start = end;
        while line_start > span.start && bytes[line_start - 1] != b'\n' {
            line_start -= 1;
        }
        if line_start <= span.start {
            break;
        }
        let line = &source[line_start..end];
        if line.trim().is_empty() || line.starts_with(';') {
            end = line_start;
        } else {
            break;
        }
    }

    Span::new(span.start, end)
}

/// Append `#<tag>` to a Beancount transaction's header line while preserving
/// existing tags, links, inline comments, multiline quoted narrations, and line
/// endings.
///
/// If `#<tag>` is already present as a standalone tag on the transaction header,
/// returns `raw_text` unchanged.
pub fn add_tag_to_transaction(raw_text: &str, tag: &str) -> String {
    add_header_marker_to_transaction(raw_text, '#', tag.strip_prefix('#').unwrap_or(tag))
}

/// Append `^<link>` to a Beancount transaction's header line while preserving
/// existing tags, links, inline comments, multiline quoted narrations, and line
/// endings.
///
/// If `^<link>` is already present as a standalone link on the transaction header,
/// returns `raw_text` unchanged.
pub fn add_link_to_transaction(raw_text: &str, link: &str) -> String {
    add_header_marker_to_transaction(raw_text, '^', link.strip_prefix('^').unwrap_or(link))
}

fn add_header_marker_to_transaction(raw_text: &str, sigil: char, value: &str) -> String {
    if raw_text.is_empty() || value.is_empty() {
        return raw_text.to_string();
    }

    // Find the end of the header's code section (before an unquoted `;` comment
    // or newline), respecting quoted strings and escape sequences.
    let mut in_quotes = false;
    let mut escaped = false;
    let mut header_code_end = raw_text.len();

    for (idx, ch) in raw_text.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if matches!(ch, ';' | '\r' | '\n') {
            header_code_end = idx;
            break;
        }
    }

    let header_code = &raw_text[..header_code_end];
    let trimmed_end = header_code.trim_end_matches([' ', '\t']).len();
    let prefix = &raw_text[..trimmed_end];

    if header_has_marker(prefix, sigil, value) {
        return raw_text.to_string();
    }

    let ws_between = &raw_text[trimmed_end..header_code_end];
    let rest = &raw_text[header_code_end..];

    if rest.starts_with(';') {
        let sep = if ws_between.is_empty() {
            " "
        } else {
            ws_between
        };
        format!("{prefix} {sigil}{value}{sep}{rest}")
    } else {
        format!("{prefix} {sigil}{value}{rest}")
    }
}

fn header_has_marker(header_code: &str, sigil: char, value: &str) -> bool {
    let mut in_quotes = false;
    let mut escaped = false;
    let mut token_start: Option<usize> = None;

    for (idx, ch) in header_code.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }

        if ch == '"' {
            if let Some(start) = token_start.take()
                && header_code[start..idx].strip_prefix(sigil) == Some(value)
            {
                return true;
            }
            in_quotes = true;
        } else if ch.is_whitespace() {
            if let Some(start) = token_start.take()
                && header_code[start..idx].strip_prefix(sigil) == Some(value)
            {
                return true;
            }
        } else if token_start.is_none() {
            token_start = Some(idx);
        }
    }

    if let Some(start) = token_start
        && header_code[start..].strip_prefix(sigil) == Some(value)
    {
        return true;
    }

    false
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

/// Apply a set of edits to `source`, relaxing optional blank-line cleanup if
/// adjacent edits touch, and erroring if core ranges overlap.
fn apply_edits(source: &str, edits: &mut [TextEdit]) -> Result<String> {
    edits.sort_by_key(|e| (e.core_start, e.core_end));

    // Resolve any boundary overlap caused solely by optional blank-line cleanup.
    for i in 1..edits.len() {
        if edits[i - 1].end > edits[i].start && edits[i - 1].end > edits[i - 1].core_end {
            edits[i - 1].end = edits[i - 1].core_end;
        }
        if edits[i - 1].end > edits[i].start && edits[i].start < edits[i].core_start {
            edits[i].start = edits[i].core_start;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::LoadedLedger;
    use rustledger_core::Directive;
    use tempfile::tempdir;

    #[test]
    fn test_add_tag_simple_and_with_existing_tags() {
        let simple = "\
2026-10-13 * \"check # 2343\"
  Assets:Checking 20 USD
  Income:Donor:Jane -20 USD";
        let expected = "\
2026-10-13 * \"check # 2343\" #acknowledged
  Assets:Checking 20 USD
  Income:Donor:Jane -20 USD";
        assert_eq!(add_tag_to_transaction(simple, "acknowledged"), expected);

        // Idempotent when already tagged.
        assert_eq!(add_tag_to_transaction(expected, "acknowledged"), expected);
        assert_eq!(add_tag_to_transaction(expected, "#acknowledged"), expected);

        // Appends after existing tag or link.
        let with_tag = "2026-10-13 * \"check\" #cleared ^link-1\n  Assets:Checking 10 USD";
        assert_eq!(
            add_tag_to_transaction(with_tag, "acknowledged"),
            "2026-10-13 * \"check\" #cleared ^link-1 #acknowledged\n  Assets:Checking 10 USD"
        );
    }

    #[test]
    fn test_add_link_simple_idempotent_and_with_comments() {
        let simple = "\
2026-10-26 * \"transfer\" #cleared
  Assets:Venmo -294.10 USD
  Assets:PendingChecking 294.10 USD";
        let expected = "\
2026-10-26 * \"transfer\" #cleared ^venmo-2026-10-26
  Assets:Venmo -294.10 USD
  Assets:PendingChecking 294.10 USD";
        assert_eq!(add_link_to_transaction(simple, "venmo-2026-10-26"), expected);
        assert_eq!(
            add_link_to_transaction(expected, "venmo-2026-10-26"),
            expected
        );
        assert_eq!(
            add_link_to_transaction(expected, "^venmo-2026-10-26"),
            expected
        );

        let with_comment =
            "2026-10-26 * \"transfer ; ^venmo-2026-10-26\"  ; note\n  Assets:Venmo -10 USD";
        assert_eq!(
            add_link_to_transaction(with_comment, "venmo-2026-10-26"),
            "2026-10-26 * \"transfer ; ^venmo-2026-10-26\" ^venmo-2026-10-26  ; note\n  Assets:Venmo -10 USD"
        );
    }

    #[test]
    fn test_add_tag_preserves_inline_comment_and_ignores_quoted_strings() {
        let with_comment =
            "2026-10-13 * \"check ; #acknowledged\"  ; inline note\n  Assets:Checking 20 USD";
        assert_eq!(
            add_tag_to_transaction(with_comment, "acknowledged"),
            "2026-10-13 * \"check ; #acknowledged\" #acknowledged  ; inline note\n  Assets:Checking 20 USD"
        );

        let escaped_quote =
            "2026-10-13 * \"say \\\"hi;\\\"\" ; note\n  Assets:Checking 20 USD";
        assert_eq!(
            add_tag_to_transaction(escaped_quote, "acknowledged"),
            "2026-10-13 * \"say \\\"hi;\\\"\" #acknowledged ; note\n  Assets:Checking 20 USD"
        );

        // Prefix match on another tag does not block adding `#acknowledged`.
        let similar_tag = "2026-10-13 * \"check\" #acknowledged-2026\n  Assets:Checking 20 USD";
        assert_eq!(
            add_tag_to_transaction(similar_tag, "acknowledged"),
            "2026-10-13 * \"check\" #acknowledged-2026 #acknowledged\n  Assets:Checking 20 USD"
        );
    }

    #[test]
    fn test_add_tag_preserves_crlf_and_multiline_narration() {
        let crlf = "2026-10-13 * \"check\"\r\n  Assets:Checking 20 USD\r\n  Income:Donor:Jane -20 USD";
        assert_eq!(
            add_tag_to_transaction(crlf, "acknowledged"),
            "2026-10-13 * \"check\" #acknowledged\r\n  Assets:Checking 20 USD\r\n  Income:Donor:Jane -20 USD"
        );

        let multiline = "2026-10-13 * \"line 1\nline 2\"\n  Assets:Checking 20 USD";
        assert_eq!(
            add_tag_to_transaction(multiline, "acknowledged"),
            "2026-10-13 * \"line 1\nline 2\" #acknowledged\n  Assets:Checking 20 USD"
        );
    }

    #[test]
    fn test_edit_batch_validates_syntax_and_writes_multiple_files() {
        let dir = tempdir().unwrap();
        let main_path = dir.path().join("main.beancount");
        let tx_path = dir.path().join("txs.beancount");

        fs::write(
            &main_path,
            "\
2026-01-01 open Assets:Checking USD
2026-01-01 open Income:Donor:Jane USD
include \"txs.beancount\"
",
        )
        .unwrap();
        fs::write(
            &tx_path,
            "\
2026-10-13 * \"Donation 1\"
  Assets:Checking 20 USD
  Income:Donor:Jane -20 USD

2026-10-14 * \"Donation 2\"
  Assets:Checking 30 USD
  Income:Donor:Jane -30 USD
",
        )
        .unwrap();

        let ledger = LoadedLedger::load(&main_path).unwrap();
        let mut batch = EditBatch::new();
        for spanned in &ledger.load_result.directives {
            if matches!(spanned.value, Directive::Transaction(_)) {
                let (loc, raw) = ledger
                    .directive_location_and_raw(spanned.file_id as usize, spanned.span)
                    .unwrap();
                let updated = add_tag_to_transaction(&raw, "acknowledged");
                batch
                    .replace_directive(&loc, updated, &ledger.file_sources)
                    .unwrap();
            }
        }

        let mods = batch.build_modifications(&ledger.file_sources).unwrap();
        assert_eq!(mods.len(), 1);
        let written = write_modifications(&mods).unwrap();
        assert_eq!(written.len(), 1);

        let contents = fs::read_to_string(&tx_path).unwrap();
        assert!(contents.contains("2026-10-13 * \"Donation 1\" #acknowledged"));
        assert!(contents.contains("2026-10-14 * \"Donation 2\" #acknowledged"));

        // Rejects syntactically invalid replacements.
        let mut bad_batch = EditBatch::new();
        for spanned in &ledger.load_result.directives {
            if matches!(spanned.value, Directive::Transaction(_)) {
                let (loc, _) = ledger
                    .directive_location_and_raw(spanned.file_id as usize, spanned.span)
                    .unwrap();
                bad_batch
                    .replace_directive(&loc, "NOT VALID BEANCOUNT".to_string(), &ledger.file_sources)
                    .unwrap();
                break;
            }
        }
        assert!(bad_batch.build_modifications(&ledger.file_sources).is_err());
    }

    #[test]
    fn test_edit_batch_rejects_overlapping_edits() {
        let mut sources = HashMap::new();
        sources.insert(
            0,
            (
                PathBuf::from("test.beancount"),
                "2026-10-13 * \"A\"\n  Assets:A 10 USD\n  Income:B -10 USD\n".to_string(),
            ),
        );
        let mut batch = EditBatch::new();
        batch.push(0, TextEdit::replace(Span::new(0, 16), "x".to_string()));
        batch.push(0, TextEdit::replace(Span::new(10, 20), "y".to_string()));
        assert!(batch.build_modifications(&sources).is_err());
    }

    #[test]
    fn test_trimmed_span_excludes_trailing_top_level_comments_but_keeps_indented_comments() {
        let src = "\
2026-10-06 * \"AFSC cleared\"
  Assets:Checking -150 USD
  Liabilities:Outstanding 150 USD
  ; indented note inside tx

; Top-level section comment
";
        let trimmed = trimmed_span(src, Span::new(0, src.len()));
        assert_eq!(
            &src[trimmed.start..trimmed.end],
            "\
2026-10-06 * \"AFSC cleared\"
  Assets:Checking -150 USD
  Liabilities:Outstanding 150 USD
  ; indented note inside tx"
        );
    }
}
