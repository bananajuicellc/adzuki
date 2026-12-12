use crate::edit::trimmed_span;
use anyhow::{Result, bail};
use rust_decimal::Decimal;
use rustledger_core::{Amount, MetaValue, NaiveDate, Posting, Span, Spanned, Transaction};
use rustledger_loader::{LoadError, LoadResult, Loader};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Exact source file location of a Beancount directive.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceLocation {
    pub file_id: usize,
    pub path: PathBuf,
    pub span: Span,
    /// 1-based starting line number in the source file.
    pub line: usize,
}

/// A loaded Beancount ledger along with the exact source text of every loaded file.
#[derive(Debug)]
pub struct LoadedLedger {
    pub load_result: LoadResult,
    pub file_sources: HashMap<usize, (PathBuf, String)>,
}

impl LoadedLedger {
    /// Load a Beancount ledger (including `include`d files) and fail loudly if
    /// any file contains syntax/parse errors so automated edits never rewrite
    /// broken syntax.
    pub fn load(path: &Path) -> Result<Self> {
        let load_result = Loader::new().load(path)?;

        for err in &load_result.errors {
            if let LoadError::ParseErrors { path, errors } = err {
                bail!(
                    "Parse error(s) in {} ({} error(s), first: {:?})",
                    path.display(),
                    errors.len(),
                    errors.first()
                );
            }
        }

        let mut file_sources = HashMap::new();
        for sf in load_result.source_map.files() {
            file_sources.insert(sf.id, (sf.path.clone(), sf.source.to_string()));
        }

        Ok(Self {
            load_result,
            file_sources,
        })
    }

    /// Resolve a directive's trimmed `SourceLocation` and exact raw source text.
    pub fn directive_location_and_raw(
        &self,
        file_id: usize,
        span: Span,
    ) -> Option<(SourceLocation, String)> {
        let sf = self.load_result.source_map.get(file_id)?;
        let trimmed = trimmed_span(&sf.source, span);
        let (line, _) = sf.line_col(trimmed.start);
        let location = SourceLocation {
            file_id,
            path: sf.path.clone(),
            span: trimmed,
            line,
        };
        let raw_text = sf.span_text(&trimmed).to_string();
        Some((location, raw_text))
    }
}

/// Return a display-friendly relative path when possible.
pub fn short_path(path: &Path, root_path: &Path) -> String {
    if let Some(root_dir) = root_path.parent()
        && let Ok(rel) = path.strip_prefix(root_dir)
    {
        return rel.display().to_string();
    }
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Extract a `NaiveDate` from transaction metadata (supporting both Date and
/// ISO-8601 String metadata values).
pub fn extract_date_meta(tx: &Transaction, key: &str) -> Option<NaiveDate> {
    match tx.meta.get(key) {
        Some(MetaValue::Date(d)) => Some(*d),
        Some(MetaValue::String(s)) => s.parse::<NaiveDate>().ok(),
        _ => None,
    }
}

/// Resolve the complete `Amount` for posting at `idx`, supporting a single
/// elided posting whose amount is interpolated as the negation of all other
/// postings in the same currency.
pub fn resolve_posting_amount(postings: &[Spanned<Posting>], idx: usize) -> Option<Amount> {
    if let Some(amount) = postings[idx].value.amount() {
        return Some(amount.clone());
    }

    // Only interpolate if units is None and every other posting has a complete
    // amount in the same currency.
    if postings[idx].value.units.is_some() {
        return None;
    }

    let mut currency: Option<String> = None;
    let mut sum = Decimal::ZERO;
    for (i, p) in postings.iter().enumerate() {
        if i == idx {
            continue;
        }
        let amt = p.value.amount()?;
        match &currency {
            Some(c) if c != amt.currency.as_str() => return None,
            None => currency = Some(amt.currency.to_string()),
            _ => {}
        }
        sum += amt.number;
    }

    currency.map(|c| Amount::new(-sum, c))
}
