pub mod rewrite;

use anyhow::{Result, bail};
use rust_decimal::Decimal;
use rustledger_core::{
    Amount, Directive, MetaValue, NaiveDate, Posting, Span, Spanned, Transaction,
};
use rustledger_loader::{LoadError, Loader};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub use rewrite::{FileModification, build_file_modifications, render_combined_transaction};

/// Exact source file location of a Beancount directive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLocation {
    pub file_id: usize,
    pub path: PathBuf,
    pub span: Span,
    /// 1-based starting line number in the source file.
    pub line: usize,
}

/// A donor transaction that deposits into a pending account (e.g. `PendingChecking`).
#[derive(Debug, Clone)]
pub struct PendingDonorTx {
    pub id: usize,
    pub date: NaiveDate,
    pub deposit_date: Option<NaiveDate>,
    pub payee: Option<String>,
    pub narration: String,
    pub donor_account: String,
    pub pending_account: String,
    pub amount: Decimal,
    pub currency: String,
    pub location: SourceLocation,
    pub raw_text: String,
    /// Byte offset of the pending posting relative to `location.span.start`.
    pub(crate) pending_posting_rel_offset: Option<usize>,
    /// Byte offset of the first posting relative to `location.span.start`.
    pub(crate) first_posting_rel_offset: Option<usize>,
}

impl PendingDonorTx {
    /// Short donor identifier without the `Income:Donor:` prefix.
    pub fn donor_short_name(&self) -> &str {
        self.donor_account
            .strip_prefix("Income:Donor:")
            .unwrap_or(&self.donor_account)
    }

    pub fn format_amount(&self) -> String {
        format_amount(self.amount, &self.currency)
    }
}

/// A 1-to-1 clearing transaction transferring from a pending account to a cleared asset account.
#[derive(Debug, Clone)]
pub struct ClearingTx {
    pub id: usize,
    pub date: NaiveDate,
    pub payee: Option<String>,
    pub narration: String,
    pub pending_account: String,
    pub cleared_account: String,
    pub amount: Decimal,
    pub currency: String,
    pub location: SourceLocation,
    pub raw_text: String,
}

impl ClearingTx {
    pub fn format_amount(&self) -> String {
        format_amount(self.amount, &self.currency)
    }
}

/// Describes how closely a clearing transaction matches a pending donor transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchReason {
    /// Clearing date exactly equals the donor transaction's `deposit-date` metadata.
    ExactDepositDate,
    /// Donor transaction has `deposit-date`, and clearing date is `delta_days` away
    /// (positive = posted after deposit-date, negative = before).
    NearDepositDate(i64),
    /// No `deposit-date` metadata; clearing date is on or after the donor transaction date.
    OnOrAfterTxDate(i64),
    /// Clearing date is before the donor transaction date (unusual).
    BeforeTxDate(i64),
}

impl MatchReason {
    /// Sort key where smaller values represent stronger matches.
    fn rank_key(self) -> (u8, i64) {
        match self {
            Self::ExactDepositDate => (0, 0),
            Self::NearDepositDate(d) if d >= 0 => (1, d),
            Self::NearDepositDate(d) => (2, d.abs()),
            Self::OnOrAfterTxDate(d) => (3, d),
            Self::BeforeTxDate(d) => (4, d.abs()),
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::ExactDepositDate => "exact deposit-date".to_string(),
            Self::NearDepositDate(d) if d > 0 => format!("deposit-date +{d}d"),
            Self::NearDepositDate(d) => format!("deposit-date {d}d"),
            Self::OnOrAfterTxDate(0) => "same day as check".to_string(),
            Self::OnOrAfterTxDate(d) => format!("+{d}d after check"),
            Self::BeforeTxDate(d) => format!("WARN: {d}d before check"),
        }
    }
}

/// A candidate clearing transaction for a given pending donor transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateMatch {
    pub clearing_id: usize,
    pub reason: MatchReason,
}

/// Summary returned after writing staged combines to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplySummary {
    pub combined_count: usize,
    pub modified_files: Vec<PathBuf>,
}

/// Workspace holding loaded pending donor transactions, clearing transactions,
/// and staged combine pairs.
#[derive(Debug)]
pub struct CombineWorkspace {
    pub root_path: PathBuf,
    pub pending_account_filter: Option<String>,
    pub pending_donors: Vec<PendingDonorTx>,
    pub clearings: Vec<ClearingTx>,
    pub file_sources: HashMap<usize, (PathBuf, String)>,
    /// Staged `(donor_id, clearing_id)` pairs awaiting write.
    staged: Vec<(usize, usize)>,
}

impl CombineWorkspace {
    /// Load a Beancount ledger (including `include`d files) and extract all
    /// pending donor transactions and 1-to-1 clearing transactions.
    pub fn from_beancount(
        path: PathBuf,
        pending_account_filter: Option<String>,
    ) -> Result<Self> {
        let result = Loader::new().load(&path)?;

        // Fail loudly if any file had parse errors so we never rewrite broken syntax.
        for err in &result.errors {
            if let LoadError::ParseErrors { path, errors } = err {
                bail!(
                    "Parse error(s) in {} ({} error(s), first: {:?})",
                    path.display(),
                    errors.len(),
                    errors[0]
                );
            }
        }

        let mut file_sources = HashMap::new();
        for sf in result.source_map.files() {
            file_sources.insert(sf.id, (sf.path.clone(), sf.source.to_string()));
        }

        let mut pending_donors = Vec::new();
        let mut clearings = Vec::new();

        for spanned in &result.directives {
            let Directive::Transaction(tx) = &spanned.value else {
                continue;
            };
            let file_id = spanned.file_id as usize;
            let Some(sf) = result.source_map.get(file_id) else {
                continue;
            };

            let trimmed = rewrite::trimmed_span(&sf.source, spanned.span);
            let (line, _) = sf.line_col(trimmed.start);
            let location = SourceLocation {
                file_id,
                path: sf.path.clone(),
                span: trimmed,
                line,
            };
            let raw_text = sf.span_text(&trimmed).to_string();

            if let Some(donor) = extract_pending_donor(
                tx,
                &location,
                &raw_text,
                pending_account_filter.as_deref(),
            ) {
                pending_donors.push(donor);
            } else if let Some(clearing) = extract_clearing(
                tx,
                &location,
                &raw_text,
                pending_account_filter.as_deref(),
            ) {
                clearings.push(clearing);
            }
        }

        // Sort chronologically, breaking ties by file path and line number.
        pending_donors.sort_by(|a, b| {
            (a.date, &a.location.path, a.location.line).cmp(&(
                b.date,
                &b.location.path,
                b.location.line,
            ))
        });
        for (idx, donor) in pending_donors.iter_mut().enumerate() {
            donor.id = idx;
        }

        clearings.sort_by(|a, b| {
            (a.date, &a.location.path, a.location.line).cmp(&(
                b.date,
                &b.location.path,
                b.location.line,
            ))
        });
        for (idx, clearing) in clearings.iter_mut().enumerate() {
            clearing.id = idx;
        }

        Ok(Self {
            root_path: path,
            pending_account_filter,
            pending_donors,
            clearings,
            file_sources,
            staged: Vec::new(),
        })
    }

    /// Reload the ledger from disk, clearing all staged pairs.
    pub fn reload(&mut self) -> Result<()> {
        let reloaded =
            Self::from_beancount(self.root_path.clone(), self.pending_account_filter.clone())?;
        *self = reloaded;
        Ok(())
    }

    pub fn staged_pairs(&self) -> &[(usize, usize)] {
        &self.staged
    }

    pub fn staged_count(&self) -> usize {
        self.staged.len()
    }

    pub fn staged_clearing_for(&self, donor_id: usize) -> Option<usize> {
        self.staged
            .iter()
            .find_map(|&(d, c)| if d == donor_id { Some(c) } else { None })
    }

    pub fn is_clearing_staged(&self, clearing_id: usize) -> bool {
        self.staged.iter().any(|&(_, c)| c == clearing_id)
    }

    /// Stage a `(donor_id, clearing_id)` pair to be combined.
    pub fn stage(&mut self, donor_id: usize, clearing_id: usize) -> Result<()> {
        if donor_id >= self.pending_donors.len() {
            bail!("Invalid donor transaction id {donor_id}");
        }
        if clearing_id >= self.clearings.len() {
            bail!("Invalid clearing transaction id {clearing_id}");
        }
        if self.staged_clearing_for(donor_id).is_some() {
            bail!("Donor transaction is already staged");
        }
        if self.is_clearing_staged(clearing_id) {
            bail!("Clearing transaction is already staged with another donor transaction");
        }

        let donor = &self.pending_donors[donor_id];
        let clearing = &self.clearings[clearing_id];
        if donor.pending_account != clearing.pending_account
            || donor.amount != clearing.amount
            || donor.currency != clearing.currency
        {
            bail!(
                "Cannot combine mismatched transactions: {} {} ({}) vs {} {} ({})",
                donor.amount,
                donor.currency,
                donor.pending_account,
                clearing.amount,
                clearing.currency,
                clearing.pending_account
            );
        }

        self.staged.push((donor_id, clearing_id));
        Ok(())
    }

    /// Remove a donor transaction from the staged list. Returns true if it was staged.
    pub fn unstage_donor(&mut self, donor_id: usize) -> bool {
        let before = self.staged.len();
        self.staged.retain(|&(d, _)| d != donor_id);
        self.staged.len() != before
    }

    /// Return all available (unstaged) candidate clearing transactions matching
    /// `donor_id`, sorted from strongest match to weakest.
    pub fn candidates_for(&self, donor_id: usize) -> Vec<CandidateMatch> {
        let Some(donor) = self.pending_donors.get(donor_id) else {
            return Vec::new();
        };

        let mut matches: Vec<CandidateMatch> = self
            .clearings
            .iter()
            .filter(|c| {
                !self.is_clearing_staged(c.id)
                    && c.pending_account == donor.pending_account
                    && c.amount == donor.amount
                    && c.currency == donor.currency
            })
            .map(|c| CandidateMatch {
                clearing_id: c.id,
                reason: classify_match(donor, c),
            })
            .collect();

        matches.sort_by_key(|m| {
            let clearing = &self.clearings[m.clearing_id];
            (m.reason.rank_key(), clearing.date, clearing.id)
        });
        matches
    }

    /// Auto-stage every unstaged donor transaction that has a strictly unique,
    /// unambiguous 1-to-1 `ExactDepositDate` match (meaning only one clearing
    /// transaction matches that donor's `deposit-date`+amount+account, AND no
    /// other unstaged donor transaction also has that clearing transaction as an
    /// `ExactDepositDate` match).
    ///
    /// Returns the number of newly staged pairs.
    pub fn auto_stage_exact_matches(&mut self) -> usize {
        // Count how many unstaged donors claim each clearing_id as an ExactDepositDate match.
        let mut exact_claims_per_clearing: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut exact_matches_per_donor: HashMap<usize, Vec<usize>> = HashMap::new();

        for donor in &self.pending_donors {
            if self.staged_clearing_for(donor.id).is_some() {
                continue;
            }
            let exact: Vec<usize> = self
                .candidates_for(donor.id)
                .into_iter()
                .filter(|m| m.reason == MatchReason::ExactDepositDate)
                .map(|m| m.clearing_id)
                .collect();
            for &cid in &exact {
                exact_claims_per_clearing
                    .entry(cid)
                    .or_default()
                    .push(donor.id);
            }
            if !exact.is_empty() {
                exact_matches_per_donor.insert(donor.id, exact);
            }
        }

        let mut to_stage = Vec::new();
        let mut claimed_clearings = HashSet::new();

        for donor in &self.pending_donors {
            let Some(exact_cids) = exact_matches_per_donor.get(&donor.id) else {
                continue;
            };
            if exact_cids.len() != 1 {
                continue;
            }
            let cid = exact_cids[0];
            if exact_claims_per_clearing
                .get(&cid)
                .is_some_and(|claimants| claimants.len() == 1)
                && claimed_clearings.insert(cid)
            {
                to_stage.push((donor.id, cid));
            }
        }

        let mut count = 0;
        for (donor_id, clearing_id) in to_stage {
            if self.stage(donor_id, clearing_id).is_ok() {
                count += 1;
            }
        }
        count
    }

    /// Preview the combined transaction text for a donor + clearing pair.
    pub fn preview_combined(&self, donor_id: usize, clearing_id: usize) -> Option<String> {
        let donor = self.pending_donors.get(donor_id)?;
        let clearing = self.clearings.get(clearing_id)?;
        Some(render_combined_transaction(donor, clearing))
    }

    /// Compute and syntax-validate all file modifications for the currently staged pairs.
    pub fn plan_modifications(&self) -> Result<Vec<FileModification>> {
        let pairs: Vec<(&PendingDonorTx, &ClearingTx)> = self
            .staged
            .iter()
            .map(|&(d, c)| (&self.pending_donors[d], &self.clearings[c]))
            .collect();
        build_file_modifications(&pairs, &self.file_sources)
    }

    /// Write all staged combines to disk after validating every modified file.
    pub fn apply_staged(&self) -> Result<ApplySummary> {
        if self.staged.is_empty() {
            return Ok(ApplySummary {
                combined_count: 0,
                modified_files: Vec::new(),
            });
        }

        let modifications = self.plan_modifications()?;
        let mut modified_files = Vec::with_capacity(modifications.len());

        for modification in &modifications {
            fs::write(&modification.path, &modification.updated)?;
            modified_files.push(modification.path.clone());
        }

        Ok(ApplySummary {
            combined_count: self.staged.len(),
            modified_files,
        })
    }
}

/// Format an amount nicely for UI display.
pub fn format_amount(amount: Decimal, currency: &str) -> String {
    if currency == "USD" {
        format!("${amount}")
    } else {
        format!("{amount} {currency}")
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

fn is_pending_account(account: &str, filter: Option<&str>) -> bool {
    if let Some(exact) = filter {
        account == exact
    } else {
        account.starts_with("Assets:")
            && account
                .split(':')
                .skip(1)
                .any(|seg| seg.starts_with("Pending"))
    }
}

fn days_between(from: NaiveDate, to: NaiveDate) -> i64 {
    from.until(to).map_or(0, |span| i64::from(span.get_days()))
}

fn classify_match(donor: &PendingDonorTx, clearing: &ClearingTx) -> MatchReason {
    if let Some(deposit_date) = donor.deposit_date {
        let delta = days_between(deposit_date, clearing.date);
        if delta == 0 {
            MatchReason::ExactDepositDate
        } else {
            MatchReason::NearDepositDate(delta)
        }
    } else {
        let delta = days_between(donor.date, clearing.date);
        if delta >= 0 {
            MatchReason::OnOrAfterTxDate(delta)
        } else {
            MatchReason::BeforeTxDate(delta)
        }
    }
}

fn extract_deposit_date(tx: &Transaction) -> Option<NaiveDate> {
    match tx.meta.get("deposit-date") {
        Some(MetaValue::Date(d)) => Some(*d),
        Some(MetaValue::String(s)) => s.parse::<NaiveDate>().ok(),
        _ => None,
    }
}

/// Resolve the complete `Amount` for posting at `idx`, supporting a single
/// elided posting whose amount is interpolated as the negation of all other
/// postings in the same currency.
fn resolve_posting_amount(postings: &[Spanned<Posting>], idx: usize) -> Option<Amount> {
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

fn extract_pending_donor(
    tx: &Transaction,
    location: &SourceLocation,
    raw_text: &str,
    pending_account_filter: Option<&str>,
) -> Option<PendingDonorTx> {
    let donor_account = tx
        .postings
        .iter()
        .find(|p| p.value.account.starts_with("Income:Donor:"))?
        .value
        .account
        .to_string();

    // Find all postings targeting a pending account.
    let pending_indices: Vec<usize> = tx
        .postings
        .iter()
        .enumerate()
        .filter(|(_, p)| is_pending_account(p.value.account.as_str(), pending_account_filter))
        .map(|(i, _)| i)
        .collect();

    if pending_indices.len() != 1 {
        return None;
    }

    let pending_idx = pending_indices[0];
    let amount = resolve_posting_amount(&tx.postings, pending_idx)?;
    if amount.number <= Decimal::ZERO {
        return None;
    }

    let pending_posting = &tx.postings[pending_idx];
    let pending_posting_rel_offset = pending_posting
        .span
        .start
        .checked_sub(location.span.start);
    let first_posting_rel_offset = tx
        .postings
        .first()
        .and_then(|p| p.span.start.checked_sub(location.span.start));

    Some(PendingDonorTx {
        id: 0,
        date: tx.date,
        deposit_date: extract_deposit_date(tx),
        payee: tx.payee.as_ref().map(|p| p.to_string()),
        narration: tx.narration.to_string(),
        donor_account,
        pending_account: pending_posting.value.account.to_string(),
        amount: amount.number,
        currency: amount.currency.to_string(),
        location: location.clone(),
        raw_text: raw_text.to_string(),
        pending_posting_rel_offset,
        first_posting_rel_offset,
    })
}

fn extract_clearing(
    tx: &Transaction,
    location: &SourceLocation,
    raw_text: &str,
    pending_account_filter: Option<&str>,
) -> Option<ClearingTx> {
    // Only match simple 1-to-1 transfers (exactly 2 postings, no Income:Donor).
    if tx.postings.len() != 2 {
        return None;
    }
    if tx
        .postings
        .iter()
        .any(|p| p.value.account.starts_with("Income:Donor:"))
    {
        return None;
    }

    let (pending_idx, cleared_idx) = match (
        is_pending_account(tx.postings[0].value.account.as_str(), pending_account_filter),
        is_pending_account(tx.postings[1].value.account.as_str(), pending_account_filter),
    ) {
        (true, false) => (0, 1),
        (false, true) => (1, 0),
        _ => return None,
    };

    let cleared_account = tx.postings[cleared_idx].value.account.as_str();
    if !cleared_account.starts_with("Assets:") {
        return None;
    }

    let pending_amt = resolve_posting_amount(&tx.postings, pending_idx)?;
    let cleared_amt = resolve_posting_amount(&tx.postings, cleared_idx)?;

    // Pending account must decrease (negative), cleared asset account must increase by exact opposite.
    if pending_amt.number >= Decimal::ZERO {
        return None;
    }
    if cleared_amt.number != -pending_amt.number || cleared_amt.currency != pending_amt.currency {
        return None;
    }

    Some(ClearingTx {
        id: 0,
        date: tx.date,
        payee: tx.payee.as_ref().map(|p| p.to_string()),
        narration: tx.narration.to_string(),
        pending_account: tx.postings[pending_idx].value.account.to_string(),
        cleared_account: cleared_account.to_string(),
        amount: cleared_amt.number,
        currency: cleared_amt.currency.to_string(),
        location: location.clone(),
        raw_text: raw_text.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn get_test_data_path(filename: &str) -> PathBuf {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push("tests");
        path.push("data");
        path.push(filename);
        path
    }

    #[test]
    fn test_loads_standalone_donors_and_clearings() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");

        assert_eq!(ws.pending_donors.len(), 5);
        assert_eq!(ws.clearings.len(), 4);

        // First donor is LiangJulie ($20) with exact deposit-date match.
        let julie = &ws.pending_donors[0];
        assert_eq!(julie.donor_account, "Income:Donor:LiangJulie");
        assert_eq!(julie.amount, Decimal::from(20));
        let julie_cands = ws.candidates_for(julie.id);
        assert_eq!(julie_cands.len(), 1);
        assert_eq!(julie_cands[0].reason, MatchReason::ExactDepositDate);

        // Second donor is SmithJane ($98.76 net after $1.24 fee), posted 2 days after deposit-date.
        let jane = &ws.pending_donors[1];
        assert_eq!(jane.donor_account, "Income:Donor:SmithJane");
        assert_eq!(jane.amount, "98.76".parse::<Decimal>().unwrap());
        let jane_cands = ws.candidates_for(jane.id);
        assert_eq!(jane_cands.len(), 1);
        assert_eq!(jane_cands[0].reason, MatchReason::NearDepositDate(2));

        // Ambiguous $50 checks each match both $50 deposits, ordered by closest date.
        let john_cands = ws.candidates_for(ws.pending_donors[2].id);
        assert_eq!(john_cands.len(), 2);
        assert_eq!(john_cands[0].reason, MatchReason::OnOrAfterTxDate(4));
        assert_eq!(john_cands[1].reason, MatchReason::OnOrAfterTxDate(5));

        // Unmatched $75 check has 0 candidates.
        let unmatched_cands = ws.candidates_for(ws.pending_donors[4].id);
        assert!(unmatched_cands.is_empty());
    }

    #[test]
    fn test_render_combined_matches_user_example() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");

        let julie = &ws.pending_donors[0];
        let clearing_id = ws.candidates_for(julie.id)[0].clearing_id;
        let combined = ws
            .preview_combined(julie.id, clearing_id)
            .expect("should preview combined transaction");

        let expected = "\
2026-10-23 * \"check # ***2325\" #acknowledged #cleared
  deposit-date: 2026-10-30
  posted-date: 2026-10-30
  Income:Donor:LiangJulie -20 USD
  Assets:OperatingFund:FifthThirdBank:Checking 20 USD";
        assert_eq!(combined, expected);
    }

    #[test]
    fn test_render_combined_preserves_column_alignment_and_indent() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");

        let jane = &ws.pending_donors[1];
        let clearing_id = ws.candidates_for(jane.id)[0].clearing_id;
        let combined = ws
            .preview_combined(jane.id, clearing_id)
            .expect("should preview combined transaction");

        let expected = "\
2026-10-25 * \"Venmo donation\"
    deposit-date: 2026-10-28
    posted-date: 2026-10-30
    Income:Donor:SmithJane                                      -100.00 USD
    Expenses:Fees:Checking                                         1.24 USD
    Assets:OperatingFund:FifthThirdBank:Checking                  98.76 USD";
        assert_eq!(combined, expected);
    }

    #[test]
    fn test_render_combined_without_deposit_date_inserts_posted_date_after_header() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");

        let john = &ws.pending_donors[2];
        let clearing_id = ws.candidates_for(john.id)[0].clearing_id;
        let combined = ws
            .preview_combined(john.id, clearing_id)
            .expect("should preview combined transaction");

        let expected = "\
2026-11-01 * \"check # 3001\"
  posted-date: 2026-11-05
  Income:Donor:DoeJohn -50 USD
  Assets:OperatingFund:FifthThirdBank:Checking 50 USD";
        assert_eq!(combined, expected);
    }

    #[test]
    fn test_auto_stage_only_stages_unambiguous_exact_matches() {
        let mut ws =
            CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
                .expect("should load standalone.beancount");

        let count = ws.auto_stage_exact_matches();
        assert_eq!(count, 1);
        assert_eq!(ws.staged_count(), 1);
        assert!(ws.staged_clearing_for(0).is_some());
        assert!(ws.staged_clearing_for(1).is_none());
    }

    #[test]
    fn test_auto_stage_skips_ambiguous_exact_deposit_date_matches() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("ambiguous.beancount");
        fs::write(
            &file,
            "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Income:Donor:Alice USD
2026-01-01 open Income:Donor:Bob USD

2026-10-23 * \"check 1\"
  deposit-date: 2026-10-30
  Income:Donor:Alice -20 USD
  Assets:OperatingFund:FifthThirdBank:PendingChecking 20 USD

2026-10-24 * \"check 2\"
  deposit-date: 2026-10-30
  Income:Donor:Bob -20 USD
  Assets:OperatingFund:FifthThirdBank:PendingChecking 20 USD

2026-10-30 * \"mobile deposit\"
  Assets:OperatingFund:FifthThirdBank:PendingChecking -20 USD
  Assets:OperatingFund:FifthThirdBank:Checking 20 USD
",
        )
        .unwrap();

        let mut ws = CombineWorkspace::from_beancount(file, None).unwrap();
        assert_eq!(ws.auto_stage_exact_matches(), 0);
        assert_eq!(ws.staged_count(), 0);
    }

    #[test]
    fn test_staging_removes_clearing_from_other_donors_candidates() {
        let mut ws =
            CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
                .expect("should load standalone.beancount");

        let john_id = ws.pending_donors[2].id;
        let jan_id = ws.pending_donors[3].id;
        assert_eq!(ws.candidates_for(john_id).len(), 2);
        assert_eq!(ws.candidates_for(jan_id).len(), 2);

        let first_clearing = ws.candidates_for(john_id)[0].clearing_id;
        ws.stage(john_id, first_clearing).unwrap();

        // Jan now sees only the 1 remaining $50 deposit.
        let remaining = ws.candidates_for(jan_id);
        assert_eq!(remaining.len(), 1);
        assert_ne!(remaining[0].clearing_id, first_clearing);

        // Unstaging restores both candidates.
        assert!(ws.unstage_donor(john_id));
        assert_eq!(ws.candidates_for(jan_id).len(), 2);
    }

    #[test]
    fn test_apply_staged_on_single_file_and_reload() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("ledger.beancount");
        let original = "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Income:Donor:LiangJulie USD

2026-10-23 * \"check # ***2325\" #acknowledged #cleared
  deposit-date: 2026-10-30
  Income:Donor:LiangJulie -20 USD
  Assets:OperatingFund:FifthThirdBank:PendingChecking 20 USD

2026-10-30 * \"mobile deposit\"
  Assets:OperatingFund:FifthThirdBank:PendingChecking -20 USD
  Assets:OperatingFund:FifthThirdBank:Checking 20 USD
";
        fs::write(&file, original).unwrap();

        let mut ws = CombineWorkspace::from_beancount(file.clone(), None).unwrap();
        assert_eq!(ws.auto_stage_exact_matches(), 1);
        let summary = ws.apply_staged().unwrap();
        assert_eq!(summary.combined_count, 1);
        assert_eq!(summary.modified_files.len(), 1);

        let updated = fs::read_to_string(&file).unwrap();
        let expected = "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Income:Donor:LiangJulie USD

2026-10-23 * \"check # ***2325\" #acknowledged #cleared
  deposit-date: 2026-10-30
  posted-date: 2026-10-30
  Income:Donor:LiangJulie -20 USD
  Assets:OperatingFund:FifthThirdBank:Checking 20 USD
";
        assert_eq!(updated, expected);

        ws.reload().unwrap();
        assert!(ws.pending_donors.is_empty());
        assert!(ws.clearings.is_empty());
    }

    #[test]
    fn test_apply_staged_preserves_crlf_and_handles_elided_amount() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("crlf.beancount");
        let original = concat!(
            "2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD\r\n",
            "2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD\r\n",
            "2026-01-01 open Income:Donor:LiangJulie USD\r\n",
            "\r\n",
            "2026-10-23 * \"check # ***2325\" #acknowledged #cleared\r\n",
            "  deposit-date: 2026-10-30\r\n",
            "  Income:Donor:LiangJulie -20 USD\r\n",
            "  Assets:OperatingFund:FifthThirdBank:PendingChecking\r\n",
            "\r\n",
            "2026-10-30 * \"mobile deposit\"\r\n",
            "  Assets:OperatingFund:FifthThirdBank:PendingChecking -20 USD\r\n",
            "  Assets:OperatingFund:FifthThirdBank:Checking\r\n",
        );
        fs::write(&file, original).unwrap();

        let mut ws = CombineWorkspace::from_beancount(file.clone(), None).unwrap();
        assert_eq!(ws.pending_donors.len(), 1);
        assert_eq!(ws.clearings.len(), 1);
        assert_eq!(ws.auto_stage_exact_matches(), 1);
        ws.apply_staged().unwrap();

        let updated = fs::read_to_string(&file).unwrap();
        let expected = concat!(
            "2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD\r\n",
            "2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD\r\n",
            "2026-01-01 open Income:Donor:LiangJulie USD\r\n",
            "\r\n",
            "2026-10-23 * \"check # ***2325\" #acknowledged #cleared\r\n",
            "  deposit-date: 2026-10-30\r\n",
            "  posted-date: 2026-10-30\r\n",
            "  Income:Donor:LiangJulie -20 USD\r\n",
            "  Assets:OperatingFund:FifthThirdBank:Checking\r\n",
        );
        assert_eq!(updated, expected);
    }

    #[test]
    fn test_apply_staged_across_included_files() {
        let dir = tempdir().unwrap();
        for name in [
            "split.beancount",
            "split-accounts.beancount",
            "split-donations.beancount",
            "split-deposits.beancount",
        ] {
            fs::copy(get_test_data_path(name), dir.path().join(name)).unwrap();
        }

        let root = dir.path().join("split.beancount");
        let mut ws = CombineWorkspace::from_beancount(root, None).unwrap();
        assert_eq!(ws.pending_donors.len(), 2);
        assert_eq!(ws.clearings.len(), 2);

        let staged = ws.auto_stage_exact_matches();
        assert_eq!(staged, 2);

        let summary = ws.apply_staged().unwrap();
        assert_eq!(summary.combined_count, 2);
        assert_eq!(summary.modified_files.len(), 2);

        let donations = fs::read_to_string(dir.path().join("split-donations.beancount")).unwrap();
        assert!(donations.contains("posted-date: 2026-10-30"));
        assert!(donations.contains("posted-date: 2026-10-31"));
        assert!(!donations.contains("PendingChecking"));

        let deposits = fs::read_to_string(dir.path().join("split-deposits.beancount")).unwrap();
        assert!(deposits.trim().is_empty());

        ws.reload().unwrap();
        assert!(ws.pending_donors.is_empty());
        assert!(ws.clearings.is_empty());
    }
}
