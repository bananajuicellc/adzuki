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

/// Whether a pending/clearing pair represents incoming pending deposits or
/// outgoing outstanding checks/payments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CombineKind {
    /// Incoming funds: `Assets:*:Pending*` (+amount) cleared by
    /// `Assets:*:Pending*` (-amount) -> cleared `Assets:*` (+amount).
    PendingIncome,
    /// Outgoing payments/checks: `Liabilities:*:Outstanding*` (-amount) cleared by
    /// cleared `Assets:*` (-amount) -> `Liabilities:*:Outstanding*` (+amount).
    OutstandingPayment,
}

/// Exact source file location of a Beancount directive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLocation {
    pub file_id: usize,
    pub path: PathBuf,
    pub span: Span,
    /// 1-based starting line number in the source file.
    pub line: usize,
}

/// A primary transaction using a transient pending/outstanding account
/// (e.g. a donor deposit into `Assets:*:PendingChecking`, or an expense/check
/// credited to `Liabilities:*:OutstandingChecking`).
#[derive(Debug, Clone)]
pub struct PendingTx {
    pub id: usize,
    pub kind: CombineKind,
    pub date: NaiveDate,
    pub deposit_date: Option<NaiveDate>,
    pub payee: Option<String>,
    pub narration: String,
    /// Primary counterpart account (e.g. `Income:Donor:LiangJulie` or
    /// `Expenses:ContributionsToOthers:AFSC`).
    pub counterpart_account: String,
    /// Transient account to be replaced by the cleared account.
    pub transient_account: String,
    /// Positive magnitude of the pending/outstanding amount.
    pub amount: Decimal,
    pub currency: String,
    pub location: SourceLocation,
    pub raw_text: String,
    /// Byte offset of the transient posting relative to `location.span.start`.
    pub(crate) transient_posting_rel_offset: Option<usize>,
    /// Byte offset of the first posting relative to `location.span.start`.
    pub(crate) first_posting_rel_offset: Option<usize>,
}

impl PendingTx {
    /// Compact label for the counterpart account (e.g. `LiangJulie` or `AFSC`).
    pub fn counterpart_short_name(&self) -> &str {
        if let Some(donor) = self.counterpart_account.strip_prefix("Income:Donor:") {
            return donor;
        }
        self.counterpart_account
            .rsplit(':')
            .next()
            .unwrap_or(&self.counterpart_account)
    }

    /// Format amount with sign reflecting cash flow direction (`+$20` vs `-$150`).
    pub fn format_signed_amount(&self) -> String {
        let sign = match self.kind {
            CombineKind::PendingIncome => "+",
            CombineKind::OutstandingPayment => "-",
        };
        format!("{sign}{}", format_amount(self.amount, &self.currency))
    }

    pub fn format_amount(&self) -> String {
        format_amount(self.amount, &self.currency)
    }
}

/// A 1-to-1 clearing transaction transferring between a transient account
/// (`Assets:*:Pending*` or `Liabilities:*:Outstanding*`) and a cleared `Assets:*` account.
#[derive(Debug, Clone)]
pub struct ClearingTx {
    pub id: usize,
    pub kind: CombineKind,
    pub date: NaiveDate,
    pub payee: Option<String>,
    pub narration: String,
    pub transient_account: String,
    pub cleared_account: String,
    /// Positive magnitude of the cleared transfer.
    pub amount: Decimal,
    pub currency: String,
    pub location: SourceLocation,
    pub raw_text: String,
}

impl ClearingTx {
    pub fn format_amount(&self) -> String {
        format_amount(self.amount, &self.currency)
    }

    /// Combined bank statement description from payee and/or narration for the
    /// `bank-description` metadata field.
    pub fn bank_description(&self) -> Option<String> {
        let payee = self
            .payee
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let narration = self.narration.trim();
        match (payee, narration.is_empty()) {
            (Some(p), false) => Some(format!("{p} - {narration}")),
            (Some(p), true) => Some(p.to_string()),
            (None, false) => Some(narration.to_string()),
            (None, true) => None,
        }
    }
}

/// Describes how closely a clearing transaction matches a pending/outstanding transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchReason {
    /// Clearing date exactly equals the primary transaction's `deposit-date` metadata.
    ExactDepositDate,
    /// Primary transaction has `deposit-date`, and clearing date is `delta_days` away
    /// (positive = posted after deposit-date, negative = before).
    NearDepositDate(i64),
    /// Clearing date is on or after the primary transaction date, with an
    /// optional shared keyword/check-number match between descriptions.
    OnOrAfterTxDate {
        days: i64,
        shared_keyword: Option<String>,
    },
    /// Clearing date is before the primary transaction date (unusual).
    BeforeTxDate(i64),
}

impl MatchReason {
    /// Sort key where smaller values represent stronger matches.
    fn rank_key(&self) -> (u8, u8, i64) {
        match self {
            Self::ExactDepositDate => (0, 0, 0),
            Self::NearDepositDate(d) if *d >= 0 => (1, 0, *d),
            Self::NearDepositDate(d) => (2, 0, d.abs()),
            Self::OnOrAfterTxDate {
                days,
                shared_keyword,
            } => {
                let kw_rank = if shared_keyword.is_some() { 0 } else { 1 };
                (3, kw_rank, *days)
            }
            Self::BeforeTxDate(d) => (4, 0, d.abs()),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::ExactDepositDate => "exact deposit-date".to_string(),
            Self::NearDepositDate(d) if *d > 0 => format!("deposit-date +{d}d"),
            Self::NearDepositDate(d) => format!("deposit-date {d}d"),
            Self::OnOrAfterTxDate {
                days: 0,
                shared_keyword: Some(kw),
            } => format!("same day, matches \"{kw}\""),
            Self::OnOrAfterTxDate {
                days: 0,
                shared_keyword: None,
            } => "same day".to_string(),
            Self::OnOrAfterTxDate {
                days,
                shared_keyword: Some(kw),
            } => format!("+{days}d, matches \"{kw}\""),
            Self::OnOrAfterTxDate {
                days,
                shared_keyword: None,
            } => format!("+{days}d"),
            Self::BeforeTxDate(d) => format!("WARN: {d}d before tx"),
        }
    }
}

/// A candidate clearing transaction for a given pending/outstanding transaction.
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

/// Workspace holding loaded pending/outstanding transactions, clearing transactions,
/// and staged combine pairs.
#[derive(Debug)]
pub struct CombineWorkspace {
    pub root_path: PathBuf,
    pub account_filter: Option<String>,
    pub pending_txs: Vec<PendingTx>,
    pub clearings: Vec<ClearingTx>,
    pub file_sources: HashMap<usize, (PathBuf, String)>,
    /// Staged `(pending_id, clearing_id)` pairs awaiting write.
    staged: Vec<(usize, usize)>,
}

impl CombineWorkspace {
    /// Load a Beancount ledger (including `include`d files) and extract all
    /// pending/outstanding transactions and 1-to-1 clearing transactions.
    pub fn from_beancount(path: PathBuf, account_filter: Option<String>) -> Result<Self> {
        let result = Loader::new().load(&path)?;

        // Fail loudly if any file had parse errors so we never rewrite broken syntax.
        for err in &result.errors {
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
        for sf in result.source_map.files() {
            file_sources.insert(sf.id, (sf.path.clone(), sf.source.to_string()));
        }

        let mut pending_txs = Vec::new();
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

            if let Some(clearing) =
                extract_clearing(tx, &location, &raw_text, account_filter.as_deref())
            {
                clearings.push(clearing);
            } else if let Some(pending) =
                extract_pending(tx, &location, &raw_text, account_filter.as_deref())
            {
                pending_txs.push(pending);
            }
        }

        // Sort chronologically, breaking ties by file path and line number.
        pending_txs.sort_by(|a, b| {
            (a.date, &a.location.path, a.location.line).cmp(&(
                b.date,
                &b.location.path,
                b.location.line,
            ))
        });
        for (idx, tx) in pending_txs.iter_mut().enumerate() {
            tx.id = idx;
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
            account_filter,
            pending_txs,
            clearings,
            file_sources,
            staged: Vec::new(),
        })
    }

    /// Reload the ledger from disk, clearing all staged pairs.
    pub fn reload(&mut self) -> Result<()> {
        let reloaded = Self::from_beancount(self.root_path.clone(), self.account_filter.clone())?;
        *self = reloaded;
        Ok(())
    }

    pub fn staged_pairs(&self) -> &[(usize, usize)] {
        &self.staged
    }

    pub fn staged_count(&self) -> usize {
        self.staged.len()
    }

    pub fn staged_clearing_for(&self, pending_id: usize) -> Option<usize> {
        self.staged
            .iter()
            .find_map(|&(p, c)| if p == pending_id { Some(c) } else { None })
    }

    pub fn is_clearing_staged(&self, clearing_id: usize) -> bool {
        self.staged.iter().any(|&(_, c)| c == clearing_id)
    }

    /// Stage a `(pending_id, clearing_id)` pair to be combined.
    pub fn stage(&mut self, pending_id: usize, clearing_id: usize) -> Result<()> {
        if pending_id >= self.pending_txs.len() {
            bail!("Invalid pending transaction id {pending_id}");
        }
        if clearing_id >= self.clearings.len() {
            bail!("Invalid clearing transaction id {clearing_id}");
        }
        if self.staged_clearing_for(pending_id).is_some() {
            bail!("Transaction is already staged");
        }
        if self.is_clearing_staged(clearing_id) {
            bail!("Clearing transaction is already staged with another transaction");
        }

        let primary = &self.pending_txs[pending_id];
        let clearing = &self.clearings[clearing_id];
        if primary.kind != clearing.kind
            || primary.transient_account != clearing.transient_account
            || primary.amount != clearing.amount
            || primary.currency != clearing.currency
        {
            bail!(
                "Cannot combine mismatched transactions: {} {} ({}) vs {} {} ({})",
                primary.amount,
                primary.currency,
                primary.transient_account,
                clearing.amount,
                clearing.currency,
                clearing.transient_account
            );
        }

        self.staged.push((pending_id, clearing_id));
        Ok(())
    }

    /// Remove a pending transaction from the staged list. Returns true if it was staged.
    pub fn unstage_pending(&mut self, pending_id: usize) -> bool {
        let before = self.staged.len();
        self.staged.retain(|&(p, _)| p != pending_id);
        self.staged.len() != before
    }

    /// Return all available (unstaged) candidate clearing transactions matching
    /// `pending_id`, sorted from strongest match to weakest.
    pub fn candidates_for(&self, pending_id: usize) -> Vec<CandidateMatch> {
        let Some(primary) = self.pending_txs.get(pending_id) else {
            return Vec::new();
        };

        let mut matches: Vec<CandidateMatch> = self
            .clearings
            .iter()
            .filter(|c| {
                !self.is_clearing_staged(c.id)
                    && c.kind == primary.kind
                    && c.transient_account == primary.transient_account
                    && c.amount == primary.amount
                    && c.currency == primary.currency
            })
            .map(|c| CandidateMatch {
                clearing_id: c.id,
                reason: classify_match(primary, c),
            })
            .collect();

        matches.sort_by_key(|m| {
            let clearing = &self.clearings[m.clearing_id];
            (m.reason.rank_key(), clearing.date, clearing.id)
        });
        matches
    }

    /// Auto-stage every unstaged transaction that has a strictly unique,
    /// unambiguous 1-to-1 `ExactDepositDate` match (meaning only one clearing
    /// transaction matches that transaction's `deposit-date`+amount+account,
    /// AND no other unstaged transaction also claims that clearing transaction
    /// as an `ExactDepositDate` match).
    ///
    /// Returns the number of newly staged pairs.
    pub fn auto_stage_exact_matches(&mut self) -> usize {
        let mut exact_claims_per_clearing: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut exact_matches_per_pending: HashMap<usize, Vec<usize>> = HashMap::new();

        for primary in &self.pending_txs {
            if self.staged_clearing_for(primary.id).is_some() {
                continue;
            }
            let exact: Vec<usize> = self
                .candidates_for(primary.id)
                .into_iter()
                .filter(|m| m.reason == MatchReason::ExactDepositDate)
                .map(|m| m.clearing_id)
                .collect();
            for &cid in &exact {
                exact_claims_per_clearing
                    .entry(cid)
                    .or_default()
                    .push(primary.id);
            }
            if !exact.is_empty() {
                exact_matches_per_pending.insert(primary.id, exact);
            }
        }

        let mut to_stage = Vec::new();
        let mut claimed_clearings = HashSet::new();

        for primary in &self.pending_txs {
            let Some(exact_cids) = exact_matches_per_pending.get(&primary.id) else {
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
                to_stage.push((primary.id, cid));
            }
        }

        let mut count = 0;
        for (pending_id, clearing_id) in to_stage {
            if self.stage(pending_id, clearing_id).is_ok() {
                count += 1;
            }
        }
        count
    }

    /// Preview the combined transaction text for a primary + clearing pair.
    pub fn preview_combined(&self, pending_id: usize, clearing_id: usize) -> Option<String> {
        let primary = self.pending_txs.get(pending_id)?;
        let clearing = self.clearings.get(clearing_id)?;
        Some(render_combined_transaction(primary, clearing))
    }

    /// Compute and syntax-validate all file modifications for the currently staged pairs.
    pub fn plan_modifications(&self) -> Result<Vec<FileModification>> {
        let pairs: Vec<(&PendingTx, &ClearingTx)> = self
            .staged
            .iter()
            .map(|&(p, c)| (&self.pending_txs[p], &self.clearings[c]))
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

fn classify_transient_account(account: &str, filter: Option<&str>) -> Option<CombineKind> {
    if let Some(exact) = filter {
        if account != exact {
            return None;
        }
        if account.starts_with("Liabilities:") {
            Some(CombineKind::OutstandingPayment)
        } else if account.starts_with("Assets:") {
            Some(CombineKind::PendingIncome)
        } else {
            None
        }
    } else if account.starts_with("Assets:")
        && account
            .split(':')
            .skip(1)
            .any(|seg| seg.starts_with("Pending"))
    {
        Some(CombineKind::PendingIncome)
    } else if account.starts_with("Liabilities:")
        && account
            .split(':')
            .skip(1)
            .any(|seg| seg.starts_with("Outstanding"))
    {
        Some(CombineKind::OutstandingPayment)
    } else {
        None
    }
}

fn days_between(from: NaiveDate, to: NaiveDate) -> i64 {
    from.until(to).map_or(0, |span| i64::from(span.get_days()))
}

const KEYWORD_STOPWORDS: &[&str] = &[
    "check", "cleared", "mobile", "deposit", "online", "pymt", "payment", "bill", "pay", "acct",
    "from", "with", "that", "this", "for", "and", "the", "number", "confirmation", "transfer",
    "bank", "fifth", "third",
];

fn extract_keywords(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|tok| tok.len() >= 3)
        .map(|tok| tok.to_ascii_lowercase())
        .filter(|tok| !KEYWORD_STOPWORDS.contains(&tok.as_str()))
        .collect()
}

fn find_shared_keyword(primary: &PendingTx, clearing: &ClearingTx) -> Option<String> {
    let mut primary_tokens: HashSet<String> = HashSet::new();
    primary_tokens.extend(extract_keywords(&primary.narration));
    if let Some(payee) = &primary.payee {
        primary_tokens.extend(extract_keywords(payee));
    }
    primary_tokens.extend(extract_keywords(primary.counterpart_short_name()));

    let mut clearing_tokens = extract_keywords(&clearing.narration);
    if let Some(payee) = &clearing.payee {
        clearing_tokens.extend(extract_keywords(payee));
    }

    // Prefer the longest shared keyword (e.g. a check number or org acronym).
    clearing_tokens
        .into_iter()
        .filter(|tok| primary_tokens.contains(tok))
        .max_by_key(|tok| tok.len())
}

fn classify_match(primary: &PendingTx, clearing: &ClearingTx) -> MatchReason {
    if let Some(deposit_date) = primary.deposit_date {
        let delta = days_between(deposit_date, clearing.date);
        if delta == 0 {
            MatchReason::ExactDepositDate
        } else {
            MatchReason::NearDepositDate(delta)
        }
    } else {
        let delta = days_between(primary.date, clearing.date);
        if delta >= 0 {
            MatchReason::OnOrAfterTxDate {
                days: delta,
                shared_keyword: find_shared_keyword(primary, clearing),
            }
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

fn extract_pending(
    tx: &Transaction,
    location: &SourceLocation,
    raw_text: &str,
    account_filter: Option<&str>,
) -> Option<PendingTx> {
    // Find all postings targeting a transient pending/outstanding account.
    let transient_postings: Vec<(usize, CombineKind)> = tx
        .postings
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            classify_transient_account(p.value.account.as_str(), account_filter).map(|k| (i, k))
        })
        .collect();

    if transient_postings.len() != 1 {
        return None;
    }

    let (transient_idx, kind) = transient_postings[0];
    let amount = resolve_posting_amount(&tx.postings, transient_idx)?;

    let counterpart_account = match kind {
        CombineKind::PendingIncome => {
            // Pending income must deposit positive funds into the pending asset account
            // and originate from an Income:Donor:* account.
            if amount.number <= Decimal::ZERO {
                return None;
            }
            tx.postings
                .iter()
                .find(|p| p.value.account.starts_with("Income:Donor:"))?
                .value
                .account
                .to_string()
        }
        CombineKind::OutstandingPayment => {
            // Outstanding check/payment credits (negative amount) the outstanding
            // liability account; counterpart is typically Expenses:* (or any non-transient posting).
            if amount.number >= Decimal::ZERO {
                return None;
            }
            tx.postings
                .iter()
                .enumerate()
                .find(|(i, p)| *i != transient_idx && p.value.account.starts_with("Expenses:"))
                .or_else(|| {
                    tx.postings
                        .iter()
                        .enumerate()
                        .find(|(i, _)| *i != transient_idx)
                })?
                .1
                .value
                .account
                .to_string()
        }
    };

    let transient_posting = &tx.postings[transient_idx];
    let transient_posting_rel_offset = transient_posting
        .span
        .start
        .checked_sub(location.span.start);
    let first_posting_rel_offset = tx
        .postings
        .first()
        .and_then(|p| p.span.start.checked_sub(location.span.start));

    Some(PendingTx {
        id: 0,
        kind,
        date: tx.date,
        deposit_date: extract_deposit_date(tx),
        payee: tx.payee.as_ref().map(|p| p.to_string()),
        narration: tx.narration.to_string(),
        counterpart_account,
        transient_account: transient_posting.value.account.to_string(),
        amount: amount.number.abs(),
        currency: amount.currency.to_string(),
        location: location.clone(),
        raw_text: raw_text.to_string(),
        transient_posting_rel_offset,
        first_posting_rel_offset,
    })
}

fn extract_clearing(
    tx: &Transaction,
    location: &SourceLocation,
    raw_text: &str,
    account_filter: Option<&str>,
) -> Option<ClearingTx> {
    // Only match simple 1-to-1 transfers (exactly 2 postings).
    if tx.postings.len() != 2 {
        return None;
    }

    let k0 = classify_transient_account(tx.postings[0].value.account.as_str(), account_filter);
    let k1 = classify_transient_account(tx.postings[1].value.account.as_str(), account_filter);

    let (transient_idx, cleared_idx, kind) = match (k0, k1) {
        (Some(k), None) => (0, 1, k),
        (None, Some(k)) => (1, 0, k),
        _ => return None,
    };

    let cleared_account = tx.postings[cleared_idx].value.account.as_str();
    if !cleared_account.starts_with("Assets:") {
        return None;
    }

    let transient_amt = resolve_posting_amount(&tx.postings, transient_idx)?;
    let cleared_amt = resolve_posting_amount(&tx.postings, cleared_idx)?;

    if cleared_amt.number != -transient_amt.number || cleared_amt.currency != transient_amt.currency
    {
        return None;
    }

    // Check expected clearing sign direction:
    // - PendingIncome clears by decreasing Assets:*:Pending* (< 0) and increasing cleared Assets:* (> 0).
    // - OutstandingPayment clears by increasing Liabilities:*:Outstanding* (> 0) and decreasing cleared Assets:* (< 0).
    match kind {
        CombineKind::PendingIncome => {
            if transient_amt.number >= Decimal::ZERO {
                return None;
            }
        }
        CombineKind::OutstandingPayment => {
            if transient_amt.number <= Decimal::ZERO {
                return None;
            }
        }
    }

    Some(ClearingTx {
        id: 0,
        kind,
        date: tx.date,
        payee: tx.payee.as_ref().map(|p| p.to_string()),
        narration: tx.narration.to_string(),
        transient_account: tx.postings[transient_idx].value.account.to_string(),
        cleared_account: cleared_account.to_string(),
        amount: transient_amt.number.abs(),
        currency: transient_amt.currency.to_string(),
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
    fn test_loads_standalone_donors_outstanding_and_clearings() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");

        // 5 pending income + 2 outstanding payments = 7 primary transactions
        assert_eq!(ws.pending_txs.len(), 7);
        // 4 deposit clearings + 2 check clearings = 6 clearing transactions
        assert_eq!(ws.clearings.len(), 6);

        // First chronologically: AFSC outstanding check ($150) on 2026-09-30.
        let afsc = &ws.pending_txs[0];
        assert_eq!(afsc.kind, CombineKind::OutstandingPayment);
        assert_eq!(afsc.counterpart_account, "Expenses:ContributionsToOthers:AFSC");
        assert_eq!(afsc.amount, Decimal::from(150));
        let afsc_cands = ws.candidates_for(afsc.id);
        assert_eq!(afsc_cands.len(), 2);
        // AFSC clearing ranks #1 ahead of another $150 check clearing due to keyword match ("afsc").
        assert_eq!(
            afsc_cands[0].reason,
            MatchReason::OnOrAfterTxDate {
                days: 6,
                shared_keyword: Some("afsc".to_string()),
            }
        );

        // LiangJulie ($20) on 2026-10-23 with exact deposit-date match.
        let julie = ws
            .pending_txs
            .iter()
            .find(|t| t.counterpart_account == "Income:Donor:LiangJulie" && t.amount == Decimal::from(20))
            .unwrap();
        assert_eq!(julie.kind, CombineKind::PendingIncome);
        let julie_cands = ws.candidates_for(julie.id);
        assert_eq!(julie_cands.len(), 1);
        assert_eq!(julie_cands[0].reason, MatchReason::ExactDepositDate);

        // SmithJane ($98.76 net after $1.24 fee), posted 2 days after deposit-date.
        let jane = ws
            .pending_txs
            .iter()
            .find(|t| t.counterpart_account == "Income:Donor:SmithJane")
            .unwrap();
        assert_eq!(jane.amount, "98.76".parse::<Decimal>().unwrap());
        let jane_cands = ws.candidates_for(jane.id);
        assert_eq!(jane_cands.len(), 1);
        assert_eq!(jane_cands[0].reason, MatchReason::NearDepositDate(2));

        // Ambiguous $50 checks each match both $50 deposits, ordered by closest date.
        let john = ws
            .pending_txs
            .iter()
            .find(|t| t.counterpart_account == "Income:Donor:DoeJohn")
            .unwrap();
        let john_cands = ws.candidates_for(john.id);
        assert_eq!(john_cands.len(), 2);
        assert_eq!(
            john_cands[0].reason,
            MatchReason::OnOrAfterTxDate {
                days: 4,
                shared_keyword: None,
            }
        );
        assert_eq!(
            john_cands[1].reason,
            MatchReason::OnOrAfterTxDate {
                days: 5,
                shared_keyword: None,
            }
        );

        // Unmatched $75 check has 0 candidates.
        let unmatched = ws
            .pending_txs
            .iter()
            .find(|t| t.amount == Decimal::from(75))
            .unwrap();
        assert!(ws.candidates_for(unmatched.id).is_empty());
    }

    #[test]
    fn test_render_combined_pending_income_uses_posted_date_and_donation_date() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");

        let julie = ws
            .pending_txs
            .iter()
            .find(|t| t.counterpart_account == "Income:Donor:LiangJulie" && t.amount == Decimal::from(20))
            .unwrap();
        let clearing_id = ws.candidates_for(julie.id)[0].clearing_id;
        let combined = ws
            .preview_combined(julie.id, clearing_id)
            .expect("should preview combined transaction");

        let expected = "\
2026-10-30 * \"check # ***2325\" #acknowledged #cleared
  deposit-date: 2026-10-30
  donation-date: 2026-10-23
  bank-description: \"mobile deposit\"
  Income:Donor:LiangJulie -20 USD
  Assets:OperatingFund:FifthThirdBank:Checking 20 USD";
        assert_eq!(combined, expected);
    }

    #[test]
    fn test_render_combined_outstanding_check_matches_user_example() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");

        let afsc = &ws.pending_txs[0];
        let clearing_id = ws.candidates_for(afsc.id)[0].clearing_id;
        let combined = ws
            .preview_combined(afsc.id, clearing_id)
            .expect("should preview combined transaction");

        let expected = "\
2026-10-06 * \"AFSC annual contribution FY26, bill pay confirmation number 7B31XO33\" #cleared
  expense-date: 2026-09-30
  bank-description: \"AFSC cleared, 5/3 Online Pymt to American F- ACCT\"
  Expenses:ContributionsToOthers:AFSC 150 USD
  Assets:OperatingFund:FifthThirdBank:Checking -150 USD";
        assert_eq!(combined, expected);
    }

    #[test]
    fn test_render_combined_preserves_column_alignment_and_indent() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");

        let jane = ws
            .pending_txs
            .iter()
            .find(|t| t.counterpart_account == "Income:Donor:SmithJane")
            .unwrap();
        let clearing_id = ws.candidates_for(jane.id)[0].clearing_id;
        let combined = ws
            .preview_combined(jane.id, clearing_id)
            .expect("should preview combined transaction");

        let expected = "\
2026-10-30 * \"Venmo donation\"
    deposit-date: 2026-10-28
    donation-date: 2026-10-25
    bank-description: \"Fifth Third - Venmo transfer\"
    Income:Donor:SmithJane                                      -100.00 USD
    Expenses:Fees:Checking                                         1.24 USD
    Assets:OperatingFund:FifthThirdBank:Checking                  98.76 USD";
        assert_eq!(combined, expected);
    }

    #[test]
    fn test_render_combined_without_deposit_date_inserts_donation_date_after_header() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");

        let john = ws
            .pending_txs
            .iter()
            .find(|t| t.counterpart_account == "Income:Donor:DoeJohn")
            .unwrap();
        let clearing_id = ws.candidates_for(john.id)[0].clearing_id;
        let combined = ws
            .preview_combined(john.id, clearing_id)
            .expect("should preview combined transaction");

        let expected = "\
2026-11-05 * \"check # 3001\"
  donation-date: 2026-11-01
  bank-description: \"mobile deposit\"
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
        let julie_id = ws
            .pending_txs
            .iter()
            .find(|t| t.counterpart_account == "Income:Donor:LiangJulie" && t.amount == Decimal::from(20))
            .unwrap()
            .id;
        assert!(ws.staged_clearing_for(julie_id).is_some());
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
    fn test_staging_removes_clearing_from_other_candidates() {
        let mut ws =
            CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
                .expect("should load standalone.beancount");

        let john_id = ws
            .pending_txs
            .iter()
            .find(|t| t.counterpart_account == "Income:Donor:DoeJohn")
            .unwrap()
            .id;
        let jan_id = ws
            .pending_txs
            .iter()
            .find(|t| t.counterpart_account == "Income:Donor:KowalskiJan")
            .unwrap()
            .id;
        assert_eq!(ws.candidates_for(john_id).len(), 2);
        assert_eq!(ws.candidates_for(jan_id).len(), 2);

        let first_clearing = ws.candidates_for(john_id)[0].clearing_id;
        ws.stage(john_id, first_clearing).unwrap();

        let remaining = ws.candidates_for(jan_id);
        assert_eq!(remaining.len(), 1);
        assert_ne!(remaining[0].clearing_id, first_clearing);

        assert!(ws.unstage_pending(john_id));
        assert_eq!(ws.candidates_for(jan_id).len(), 2);
    }

    #[test]
    fn test_apply_staged_outstanding_check_and_reload() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("outstanding.beancount");
        let original = "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:ContributionsToOthers:AFSC USD

2026-09-30 * \"AFSC annual contribution FY26, bill pay confirmation number 7B31XO33\" #cleared
  Expenses:ContributionsToOthers:AFSC 150 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -150 USD

2026-10-06 * \"AFSC cleared, 5/3 Online Pymt to American F- ACCT\" #cleared
  Assets:OperatingFund:FifthThirdBank:Checking -150 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking 150 USD
";
        fs::write(&file, original).unwrap();

        let mut ws = CombineWorkspace::from_beancount(file.clone(), None).unwrap();
        assert_eq!(ws.pending_txs.len(), 1);
        assert_eq!(ws.clearings.len(), 1);

        let cid = ws.candidates_for(0)[0].clearing_id;
        ws.stage(0, cid).unwrap();
        let summary = ws.apply_staged().unwrap();
        assert_eq!(summary.combined_count, 1);

        let updated = fs::read_to_string(&file).unwrap();
        let expected = "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:ContributionsToOthers:AFSC USD

2026-10-06 * \"AFSC annual contribution FY26, bill pay confirmation number 7B31XO33\" #cleared
  expense-date: 2026-09-30
  bank-description: \"AFSC cleared, 5/3 Online Pymt to American F- ACCT\"
  Expenses:ContributionsToOthers:AFSC 150 USD
  Assets:OperatingFund:FifthThirdBank:Checking -150 USD
";
        assert_eq!(updated, expected);

        ws.reload().unwrap();
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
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

2026-10-30 * \"check # ***2325\" #acknowledged #cleared
  deposit-date: 2026-10-30
  donation-date: 2026-10-23
  bank-description: \"mobile deposit\"
  Income:Donor:LiangJulie -20 USD
  Assets:OperatingFund:FifthThirdBank:Checking 20 USD
";
        assert_eq!(updated, expected);

        ws.reload().unwrap();
        assert!(ws.pending_txs.is_empty());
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
        assert_eq!(ws.pending_txs.len(), 1);
        assert_eq!(ws.clearings.len(), 1);
        assert_eq!(ws.auto_stage_exact_matches(), 1);
        ws.apply_staged().unwrap();

        let updated = fs::read_to_string(&file).unwrap();
        let expected = concat!(
            "2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD\r\n",
            "2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD\r\n",
            "2026-01-01 open Income:Donor:LiangJulie USD\r\n",
            "\r\n",
            "2026-10-30 * \"check # ***2325\" #acknowledged #cleared\r\n",
            "  deposit-date: 2026-10-30\r\n",
            "  donation-date: 2026-10-23\r\n",
            "  bank-description: \"mobile deposit\"\r\n",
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
        assert_eq!(ws.pending_txs.len(), 2);
        assert_eq!(ws.clearings.len(), 2);

        let staged = ws.auto_stage_exact_matches();
        assert_eq!(staged, 2);

        let summary = ws.apply_staged().unwrap();
        assert_eq!(summary.combined_count, 2);
        assert_eq!(summary.modified_files.len(), 2);

        let donations = fs::read_to_string(dir.path().join("split-donations.beancount")).unwrap();
        assert!(donations.contains("2026-10-30 * \"check # ***2325\""));
        assert!(donations.contains("2026-10-31 * \"check # ***2326\""));
        assert!(donations.contains("donation-date: 2026-10-23"));
        assert!(donations.contains("donation-date: 2026-10-24"));
        assert!(donations.contains("bank-description: \"mobile deposit\""));
        assert!(!donations.contains("PendingChecking"));

        let deposits = fs::read_to_string(dir.path().join("split-deposits.beancount")).unwrap();
        assert!(deposits.trim().is_empty());

        ws.reload().unwrap();
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
    }

    #[test]
    fn test_account_filter_scopes_to_single_transient_account() {
        let ws = CombineWorkspace::from_beancount(
            get_test_data_path("standalone.beancount"),
            Some("Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking".to_string()),
        )
        .unwrap();

        assert_eq!(ws.pending_txs.len(), 2);
        assert_eq!(ws.clearings.len(), 2);
        assert!(
            ws.pending_txs
                .iter()
                .all(|t| t.kind == CombineKind::OutstandingPayment)
        );
    }
}
