pub mod rewrite;

use adzuki_edit::{
    LoadedLedger, extract_date_meta, resolve_posting_amount, write_modifications,
};
use anyhow::{Result, bail};
use rust_decimal::Decimal;
use rustledger_core::{Directive, NaiveDate, Transaction};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

pub use adzuki_edit::{FileModification, SourceLocation, short_path};
pub use rewrite::{
    build_file_modifications, render_combined_transaction, render_error_fix, render_link_pair,
};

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
    pub links: Vec<String>,
    pub location: SourceLocation,
    pub raw_text: String,
    /// Byte offset of the first posting relative to `location.span.start`.
    pub(crate) first_posting_rel_offset: Option<usize>,
}

impl ClearingTx {
    pub fn format_amount(&self) -> String {
        format_amount(self.amount, &self.currency)
    }

    /// Combined bank statement description from payee and/or narration for the
    /// `bank-description` metadata field.
    pub fn bank_description(&self) -> Option<String> {
        combine_payee_and_narration(self.payee.as_deref(), &self.narration)
    }
}

/// A transaction using a transient account (`Assets:*:Pending*` or
/// `Liabilities:*:Outstanding*`) that appears uncleared and matches one or more
/// direct `Assets:*` transactions repeating the same counterpart account
/// (a likely double-posting error).
#[derive(Debug, Clone)]
pub struct PotentialErrorTx {
    pub id: usize,
    pub kind: CombineKind,
    pub date: NaiveDate,
    pub deposit_date: Option<NaiveDate>,
    pub expense_date: Option<NaiveDate>,
    pub payee: Option<String>,
    pub narration: String,
    /// Non-transient counterpart account with opposite sign to the transient posting
    /// (e.g. `Assets:OperatingFund:Venmo:Balance` or `Expenses:FacilitiesCoordinator:EslerKyr`).
    pub counterpart_account: String,
    /// Transient account (`Assets:*:Pending*` or `Liabilities:*:Outstanding*`).
    pub transient_account: String,
    /// Positive magnitude of the transient posting.
    pub amount: Decimal,
    pub currency: String,
    pub links: Vec<String>,
    pub location: SourceLocation,
    pub raw_text: String,
}

impl PotentialErrorTx {
    /// Compact label for the counterpart account (e.g. `Venmo:Balance` or `EslerKyr`).
    pub fn counterpart_short_name(&self) -> String {
        if let Some(donor) = self.counterpart_account.strip_prefix("Income:Donor:") {
            return donor.to_string();
        }
        if self.counterpart_account.starts_with("Assets:") {
            let parts: Vec<&str> = self.counterpart_account.split(':').collect();
            if parts.len() >= 3 {
                return format!("{}:{}", parts[parts.len() - 2], parts[parts.len() - 1]);
            }
        }
        self.counterpart_account
            .rsplit(':')
            .next()
            .unwrap_or(&self.counterpart_account)
            .to_string()
    }

    /// Format amount with sign reflecting cash flow direction (`+$294.10` vs `-$371.30`).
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

    /// Combined description from payee and/or narration (used for `venmo-description`).
    pub fn description(&self) -> Option<String> {
        combine_payee_and_narration(self.payee.as_deref(), &self.narration)
    }
}

/// A 2-posting non-transient transaction involving at least one cleared `Assets:*`
/// account. When paired with an uncleared `PotentialErrorTx` sharing the same
/// counterpart account and amount, the counterpart posting is likely a duplicate
/// that should target the transient account instead.
#[derive(Debug, Clone)]
pub struct DirectTx {
    pub id: usize,
    pub date: NaiveDate,
    pub expense_date: Option<NaiveDate>,
    pub payee: Option<String>,
    pub narration: String,
    /// Account with the negative posting (`-amount`).
    pub neg_account: String,
    /// Account with the positive posting (`+amount`).
    pub pos_account: String,
    /// Positive magnitude of the transaction.
    pub amount: Decimal,
    pub currency: String,
    pub links: Vec<String>,
    pub location: SourceLocation,
    pub raw_text: String,
    /// Byte offset of the negative posting relative to `location.span.start`.
    pub(crate) neg_posting_rel_offset: Option<usize>,
    /// Byte offset of the positive posting relative to `location.span.start`.
    pub(crate) pos_posting_rel_offset: Option<usize>,
    /// Byte offset of the first posting relative to `location.span.start`.
    pub(crate) first_posting_rel_offset: Option<usize>,
}

impl DirectTx {
    pub fn format_amount(&self) -> String {
        format_amount(self.amount, &self.currency)
    }

    /// Account on this direct transaction that duplicates `PotentialErrorTx::counterpart_account`
    /// for a given `CombineKind`.
    pub fn duplicate_account_for(&self, kind: CombineKind) -> &str {
        match kind {
            CombineKind::PendingIncome => &self.neg_account,
            CombineKind::OutstandingPayment => &self.pos_account,
        }
    }

    /// Cleared `Assets:*` account on the other posting for a given `CombineKind`.
    pub fn cleared_account_for(&self, kind: CombineKind) -> &str {
        match kind {
            CombineKind::PendingIncome => &self.pos_account,
            CombineKind::OutstandingPayment => &self.neg_account,
        }
    }

    pub(crate) fn duplicate_posting_rel_offset_for(&self, kind: CombineKind) -> Option<usize> {
        match kind {
            CombineKind::PendingIncome => self.neg_posting_rel_offset,
            CombineKind::OutstandingPayment => self.pos_posting_rel_offset,
        }
    }

    /// Return true if this direct transaction is a plausible duplicate-posting
    /// counterpart for `error_tx`.
    pub fn matches_error(&self, error_tx: &PotentialErrorTx) -> bool {
        if self.amount != error_tx.amount
            || self.currency != error_tx.currency
            || self.location == error_tx.location
        {
            return false;
        }
        let dup_acct = self.duplicate_account_for(error_tx.kind);
        let cleared_acct = self.cleared_account_for(error_tx.kind);
        if dup_acct != error_tx.counterpart_account
            || !cleared_acct.starts_with("Assets:")
            || cleared_acct == error_tx.counterpart_account
        {
            return false;
        }

        // If both transactions record `expense-date`, mismatched values indicate
        // different accrual periods rather than a duplicate of the same expense.
        if let (Some(a), Some(b)) = (error_tx.expense_date, self.expense_date)
            && a != b
        {
            return false;
        }

        let same_expense_date =
            error_tx.expense_date.is_some() && error_tx.expense_date == self.expense_date;
        let near_deposit_date = error_tx
            .deposit_date
            .is_some_and(|dd| days_between(dd, self.date).abs() <= 14);
        let near_tx_date = (-7..=90).contains(&days_between(error_tx.date, self.date));

        same_expense_date || near_deposit_date || near_tx_date
    }
}

/// Rendered replacement text for both transactions in a duplicate-posting error fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedErrorFix {
    pub link: String,
    pub transient_tx: String,
    pub fixed_direct_tx: String,
    pub added_venmo_description: bool,
}

/// Rendered replacement text for linking a non-combinable transient transaction
/// with its clearing transaction while keeping both separate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedLinkPair {
    pub link: String,
    pub transient_tx: String,
    pub linked_clearing_tx: String,
    pub added_venmo_description: bool,
}

/// Describes how closely a clearing or direct transaction matches a primary transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchReason {
    /// Clearing/direct date exactly equals the primary transaction's `deposit-date` metadata.
    ExactDepositDate,
    /// Both transactions share identical `expense-date` metadata, with `days`
    /// between their header dates.
    SameExpenseDate { days: i64 },
    /// Primary transaction has `deposit-date`, and clearing/direct date is `delta_days` away
    /// (positive = posted after deposit-date, negative = before).
    NearDepositDate(i64),
    /// Clearing/direct date is on or after the primary transaction date, with an
    /// optional shared keyword/check-number match between descriptions.
    OnOrAfterTxDate {
        days: i64,
        shared_keyword: Option<String>,
    },
    /// Clearing/direct date is before the primary transaction date (unusual).
    BeforeTxDate(i64),
}

impl MatchReason {
    /// Sort key where smaller values represent stronger matches.
    fn rank_key(&self) -> (u8, u8, i64) {
        match self {
            Self::ExactDepositDate => (0, 0, 0),
            Self::SameExpenseDate { days } if *days >= 0 => (0, 1, *days),
            Self::SameExpenseDate { days } => (1, 1, days.abs()),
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
            Self::SameExpenseDate { days: 0 } => "same expense-date".to_string(),
            Self::SameExpenseDate { days } if *days > 0 => format!("same expense-date (+{days}d)"),
            Self::SameExpenseDate { days } => format!("same expense-date ({days}d)"),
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

/// A candidate direct transaction that appears to duplicate a `PotentialErrorTx`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorCandidateMatch {
    pub direct_id: usize,
    pub reason: MatchReason,
}

/// Summary returned after writing staged combines, error fixes, and links to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplySummary {
    pub combined_count: usize,
    pub fixed_count: usize,
    pub linked_count: usize,
    pub modified_files: Vec<PathBuf>,
}

/// Workspace holding loaded pending income transactions, deposit clearing
/// transactions, potential duplicate-posting errors, linkable transient/clearing
/// pairs (including all outstanding expenses), and staged edits.
#[derive(Debug)]
pub struct CombineWorkspace {
    pub root_path: PathBuf,
    pub account_filter: Option<String>,
    pub pending_txs: Vec<PendingTx>,
    pub clearings: Vec<ClearingTx>,
    pub potential_errors: Vec<PotentialErrorTx>,
    pub direct_txs: Vec<DirectTx>,
    pub linkable_txs: Vec<PotentialErrorTx>,
    pub linkable_clearings: Vec<ClearingTx>,
    pub file_sources: HashMap<usize, (PathBuf, String)>,
    /// All existing Beancount `^links` found across the ledger (for collision-free generation).
    existing_links: HashSet<String>,
    /// Staged `(pending_id, clearing_id)` combine pairs awaiting write.
    staged: Vec<(usize, usize)>,
    /// Staged `(error_id, direct_id, link)` error-fix triples awaiting write.
    staged_fixes: Vec<(usize, usize, String)>,
    /// Staged `(linkable_id, linkable_clearing_id, link)` separate-link triples awaiting write.
    staged_links: Vec<(usize, usize, String)>,
}

impl CombineWorkspace {
    /// Load a Beancount ledger (including `include`d files) and extract all
    /// pending income transactions, 1-to-1 clearing transactions,
    /// potential duplicate-posting errors, and unlinked non-combinable pairs
    /// (including all outstanding expenses/payments).
    pub fn from_beancount(path: PathBuf, account_filter: Option<String>) -> Result<Self> {
        let ledger = LoadedLedger::load(&path)?;

        let mut pending_txs = Vec::new();
        let mut all_clearings = Vec::new();
        let mut all_transient_sources = Vec::new();
        let mut direct_txs = Vec::new();
        let mut combinable_locations = HashSet::new();
        let mut existing_links = HashSet::new();

        for spanned in &ledger.load_result.directives {
            let Directive::Transaction(tx) = &spanned.value else {
                continue;
            };
            for link in &tx.links {
                existing_links.insert(link.to_string());
            }
            let Some((location, raw_text)) =
                ledger.directive_location_and_raw(spanned.file_id as usize, spanned.span)
            else {
                continue;
            };

            if let Some(clearing) =
                extract_clearing(tx, &location, &raw_text, account_filter.as_deref())
            {
                all_clearings.push(clearing);
            } else {
                if let Some(pending) =
                    extract_pending(tx, &location, &raw_text, account_filter.as_deref())
                {
                    combinable_locations.insert(pending.location.clone());
                    pending_txs.push(pending);
                }
                if let Some(transient) = extract_potential_error_source(
                    tx,
                    &location,
                    &raw_text,
                    account_filter.as_deref(),
                ) {
                    all_transient_sources.push(transient);
                } else if let Some(direct) = extract_direct_tx(tx, &location, &raw_text) {
                    direct_txs.push(direct);
                }
            }
        }

        // Pair transient transactions with existing clearing transactions so that
        // already-linked transfers/expenses are excluded from errors and combines,
        // while unlinked non-combinable pairs (including all outstanding expenses)
        // are surfaced for interactive linking.
        let pairing = pair_cleared_transients(
            &all_transient_sources,
            &all_clearings,
            &combinable_locations,
        );

        let mut clearings = Vec::new();
        let mut linkable_clearings = Vec::new();
        for (idx, c) in all_clearings.into_iter().enumerate() {
            if pairing.unlinked_linkable_clearings.contains(&idx) {
                linkable_clearings.push(c);
            } else if c.kind == CombineKind::OutstandingPayment {
                if !pairing.linked_clearings.contains(&idx) {
                    linkable_clearings.push(c);
                }
            } else if !pairing.paired_non_combinable_clearings.contains(&idx) {
                clearings.push(c);
            }
        }

        let mut potential_errors = Vec::new();
        let mut linkable_txs = Vec::new();
        for (idx, tx) in all_transient_sources.into_iter().enumerate() {
            if pairing.unlinked_linkable_transients.contains(&idx) {
                linkable_txs.push(tx);
            } else if !pairing.paired_transients.contains(&idx) {
                if direct_txs.iter().any(|d| d.matches_error(&tx)) {
                    potential_errors.push(tx);
                } else if tx.kind == CombineKind::OutstandingPayment
                    && linkable_clearings.iter().any(|c| {
                        c.kind == tx.kind
                            && c.transient_account == tx.transient_account
                            && c.amount == tx.amount
                            && c.currency == tx.currency
                    })
                {
                    linkable_txs.push(tx);
                }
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

        potential_errors.sort_by(|a, b| {
            (a.date, &a.location.path, a.location.line).cmp(&(
                b.date,
                &b.location.path,
                b.location.line,
            ))
        });
        for (idx, err_tx) in potential_errors.iter_mut().enumerate() {
            err_tx.id = idx;
        }

        direct_txs.sort_by(|a, b| {
            (a.date, &a.location.path, a.location.line).cmp(&(
                b.date,
                &b.location.path,
                b.location.line,
            ))
        });
        for (idx, direct) in direct_txs.iter_mut().enumerate() {
            direct.id = idx;
        }

        linkable_txs.sort_by(|a, b| {
            (a.date, &a.location.path, a.location.line).cmp(&(
                b.date,
                &b.location.path,
                b.location.line,
            ))
        });
        for (idx, tx) in linkable_txs.iter_mut().enumerate() {
            tx.id = idx;
        }

        linkable_clearings.sort_by(|a, b| {
            (a.date, &a.location.path, a.location.line).cmp(&(
                b.date,
                &b.location.path,
                b.location.line,
            ))
        });
        for (idx, clearing) in linkable_clearings.iter_mut().enumerate() {
            clearing.id = idx;
        }

        Ok(Self {
            root_path: path,
            account_filter,
            pending_txs,
            clearings,
            potential_errors,
            direct_txs,
            linkable_txs,
            linkable_clearings,
            file_sources: ledger.file_sources,
            existing_links,
            staged: Vec::new(),
            staged_fixes: Vec::new(),
            staged_links: Vec::new(),
        })
    }

    /// Reload the ledger from disk, clearing all staged pairs, fixes, and links.
    pub fn reload(&mut self) -> Result<()> {
        let reloaded = Self::from_beancount(self.root_path.clone(), self.account_filter.clone())?;
        *self = reloaded;
        Ok(())
    }

    pub fn staged_pairs(&self) -> &[(usize, usize)] {
        &self.staged
    }

    pub fn staged_fixes(&self) -> &[(usize, usize, String)] {
        &self.staged_fixes
    }

    pub fn staged_links(&self) -> &[(usize, usize, String)] {
        &self.staged_links
    }

    pub fn staged_combine_count(&self) -> usize {
        self.staged.len()
    }

    pub fn staged_fix_count(&self) -> usize {
        self.staged_fixes.len()
    }

    pub fn staged_link_count(&self) -> usize {
        self.staged_links.len()
    }

    /// Total number of staged operations (combines + error fixes + links).
    pub fn staged_count(&self) -> usize {
        self.staged.len() + self.staged_fixes.len() + self.staged_links.len()
    }

    pub fn staged_clearing_for(&self, pending_id: usize) -> Option<usize> {
        self.staged
            .iter()
            .find_map(|&(p, c)| if p == pending_id { Some(c) } else { None })
    }

    pub fn is_clearing_staged(&self, clearing_id: usize) -> bool {
        self.staged.iter().any(|&(_, c)| c == clearing_id)
    }

    pub fn staged_direct_for_error(&self, error_id: usize) -> Option<(usize, &str)> {
        self.staged_fixes.iter().find_map(|(e, d, link)| {
            if *e == error_id {
                Some((*d, link.as_str()))
            } else {
                None
            }
        })
    }

    pub fn is_direct_staged(&self, direct_id: usize) -> bool {
        self.staged_fixes.iter().any(|&(_, d, _)| d == direct_id)
    }

    pub fn staged_clearing_for_link(&self, linkable_id: usize) -> Option<(usize, &str)> {
        self.staged_links.iter().find_map(|(l, c, link)| {
            if *l == linkable_id {
                Some((*c, link.as_str()))
            } else {
                None
            }
        })
    }

    pub fn is_link_clearing_staged(&self, clearing_id: usize) -> bool {
        self.staged_links.iter().any(|&(_, c, _)| c == clearing_id)
    }

    fn is_location_staged(&self, location: &SourceLocation) -> bool {
        self.staged.iter().any(|&(p, c)| {
            &self.pending_txs[p].location == location || &self.clearings[c].location == location
        }) || self.staged_fixes.iter().any(|(e, d, _)| {
            &self.potential_errors[*e].location == location
                || &self.direct_txs[*d].location == location
        }) || self.staged_links.iter().any(|(l, c, _)| {
            &self.linkable_txs[*l].location == location
                || &self.linkable_clearings[*c].location == location
        })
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
        if self.is_location_staged(&self.pending_txs[pending_id].location) {
            bail!("Transaction is already staged for an error fix");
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

    /// Remove a pending transaction from the staged combine list. Returns true if it was staged.
    pub fn unstage_pending(&mut self, pending_id: usize) -> bool {
        let before = self.staged.len();
        self.staged.retain(|&(p, _)| p != pending_id);
        self.staged.len() != before
    }

    /// Stage a `(error_id, direct_id)` pair to be fixed (replaces the duplicate
    /// counterpart account on `direct_id` with the transient account and links
    /// both transactions without combining them). Returns the link name assigned.
    pub fn stage_fix(&mut self, error_id: usize, direct_id: usize) -> Result<String> {
        if error_id >= self.potential_errors.len() {
            bail!("Invalid potential error id {error_id}");
        }
        if direct_id >= self.direct_txs.len() {
            bail!("Invalid direct transaction id {direct_id}");
        }
        if self.staged_direct_for_error(error_id).is_some() {
            bail!("Potential error is already staged");
        }
        if self.is_direct_staged(direct_id) {
            bail!("Direct transaction is already staged with another error");
        }
        if self.is_location_staged(&self.potential_errors[error_id].location) {
            bail!("Transaction is already staged to be combined");
        }

        let error_tx = &self.potential_errors[error_id];
        let direct_tx = &self.direct_txs[direct_id];
        if !direct_tx.matches_error(error_tx) {
            bail!(
                "Cannot fix mismatched transactions: {} {} ({}) vs {} {}",
                error_tx.amount,
                error_tx.currency,
                error_tx.counterpart_account,
                direct_tx.amount,
                direct_tx.currency
            );
        }

        let link = self.allocate_link(error_tx, direct_tx);
        self.staged_fixes.push((error_id, direct_id, link.clone()));
        Ok(link)
    }

    /// Remove a potential error from the staged fix list. Returns true if it was staged.
    pub fn unstage_error(&mut self, error_id: usize) -> bool {
        let before = self.staged_fixes.len();
        self.staged_fixes.retain(|&(e, _, _)| e != error_id);
        self.staged_fixes.len() != before
    }

    /// Stage a `(linkable_id, clearing_id)` pair to be linked with a shared `^link`
    /// (and `venmo-description:` when Venmo-related) without combining them.
    /// Returns the link name assigned.
    pub fn stage_link(&mut self, linkable_id: usize, clearing_id: usize) -> Result<String> {
        if linkable_id >= self.linkable_txs.len() {
            bail!("Invalid linkable transaction id {linkable_id}");
        }
        if clearing_id >= self.linkable_clearings.len() {
            bail!("Invalid linkable clearing transaction id {clearing_id}");
        }
        if self.staged_clearing_for_link(linkable_id).is_some() {
            bail!("Transaction is already staged for linking");
        }
        if self.is_link_clearing_staged(clearing_id) {
            bail!("Clearing transaction is already staged with another link");
        }
        if self.is_location_staged(&self.linkable_txs[linkable_id].location)
            || self.is_location_staged(&self.linkable_clearings[clearing_id].location)
        {
            bail!("Transaction is already staged for another operation");
        }

        let transient = &self.linkable_txs[linkable_id];
        let clearing = &self.linkable_clearings[clearing_id];
        if transient.kind != clearing.kind
            || transient.transient_account != clearing.transient_account
            || transient.amount != clearing.amount
            || transient.currency != clearing.currency
        {
            bail!(
                "Cannot link mismatched transactions: {} {} ({}) vs {} {} ({})",
                transient.amount,
                transient.currency,
                transient.transient_account,
                clearing.amount,
                clearing.currency,
                clearing.transient_account
            );
        }

        let link = self.allocate_link_for_clearing(transient, clearing);
        self.staged_links
            .push((linkable_id, clearing_id, link.clone()));
        Ok(link)
    }

    /// Remove a linkable transaction from the staged link list. Returns true if it was staged.
    pub fn unstage_link(&mut self, linkable_id: usize) -> bool {
        let before = self.staged_links.len();
        self.staged_links.retain(|&(l, _, _)| l != linkable_id);
        self.staged_links.len() != before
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

    /// Return all available (unstaged) candidate direct transactions that appear
    /// to duplicate `error_id`, sorted from strongest match to weakest.
    pub fn error_candidates_for(&self, error_id: usize) -> Vec<ErrorCandidateMatch> {
        let Some(error_tx) = self.potential_errors.get(error_id) else {
            return Vec::new();
        };

        let mut matches: Vec<ErrorCandidateMatch> = self
            .direct_txs
            .iter()
            .filter(|d| !self.is_direct_staged(d.id) && d.matches_error(error_tx))
            .map(|d| ErrorCandidateMatch {
                direct_id: d.id,
                reason: classify_error_match(error_tx, d),
            })
            .collect();

        matches.sort_by_key(|m| {
            let direct = &self.direct_txs[m.direct_id];
            (m.reason.rank_key(), direct.date, direct.id)
        });
        matches
    }

    /// Return all available (unstaged) candidate clearing transactions matching
    /// non-combinable `linkable_id` for separate linking, sorted from strongest to weakest.
    pub fn link_candidates_for(&self, linkable_id: usize) -> Vec<CandidateMatch> {
        let Some(transient) = self.linkable_txs.get(linkable_id) else {
            return Vec::new();
        };

        let mut matches: Vec<CandidateMatch> = self
            .linkable_clearings
            .iter()
            .filter(|c| {
                !self.is_link_clearing_staged(c.id)
                    && c.kind == transient.kind
                    && c.transient_account == transient.transient_account
                    && c.amount == transient.amount
                    && c.currency == transient.currency
            })
            .map(|c| CandidateMatch {
                clearing_id: c.id,
                reason: classify_transient_to_clearing(transient, c),
            })
            .collect();

        matches.sort_by_key(|m| {
            let clearing = &self.linkable_clearings[m.clearing_id];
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
            if self.staged_clearing_for(primary.id).is_some()
                || self.is_location_staged(&primary.location)
            {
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

    /// Preview both fixed transactions for an error + direct transaction pair.
    pub fn preview_error_fix(
        &self,
        error_id: usize,
        direct_id: usize,
    ) -> Option<RenderedErrorFix> {
        let error_tx = self.potential_errors.get(error_id)?;
        let direct_tx = self.direct_txs.get(direct_id)?;
        let link = if let Some((staged_did, staged_link)) = self.staged_direct_for_error(error_id)
            && staged_did == direct_id
        {
            staged_link.to_string()
        } else {
            self.allocate_link(error_tx, direct_tx)
        };
        Some(render_error_fix(error_tx, direct_tx, &link))
    }

    /// Preview both linked transactions for a non-combinable transient + clearing pair.
    pub fn preview_link(&self, linkable_id: usize, clearing_id: usize) -> Option<RenderedLinkPair> {
        let transient = self.linkable_txs.get(linkable_id)?;
        let clearing = self.linkable_clearings.get(clearing_id)?;
        let link = if let Some((staged_cid, staged_link)) =
            self.staged_clearing_for_link(linkable_id)
            && staged_cid == clearing_id
        {
            staged_link.to_string()
        } else {
            self.allocate_link_for_clearing(transient, clearing)
        };
        Some(render_link_pair(transient, clearing, &link))
    }

    /// Allocate a deterministic, collision-free Beancount link name for an error fix.
    fn allocate_link(&self, error_tx: &PotentialErrorTx, direct_tx: &DirectTx) -> String {
        self.allocate_link_with(
            error_tx,
            &direct_tx.links,
            is_venmo_related(error_tx, direct_tx),
        )
    }

    /// Allocate a deterministic, collision-free Beancount link name for a separate link pair.
    fn allocate_link_for_clearing(
        &self,
        transient: &PotentialErrorTx,
        clearing: &ClearingTx,
    ) -> String {
        self.allocate_link_with(
            transient,
            &clearing.links,
            is_venmo_transient(transient) || is_venmo_clearing(clearing),
        )
    }

    fn allocate_link_with(
        &self,
        transient: &PotentialErrorTx,
        other_links: &[String],
        venmo_related: bool,
    ) -> String {
        if let Some(existing) = transient.links.first() {
            return existing.clone();
        }
        if let Some(existing) = other_links.first() {
            return existing.clone();
        }

        let prefix = if venmo_related {
            "venmo"
        } else if transient.counterpart_account.starts_with("Assets:") {
            "transfer"
        } else {
            match transient.kind {
                CombineKind::PendingIncome => "deposit",
                CombineKind::OutstandingPayment => "payment",
            }
        };
        let base = format!("{prefix}-{}", transient.date);

        let is_used = |candidate: &str| {
            self.existing_links.contains(candidate)
                || self.staged_fixes.iter().any(|(_, _, l)| l == candidate)
                || self.staged_links.iter().any(|(_, _, l)| l == candidate)
        };

        if !is_used(&base) {
            return base;
        }
        let mut suffix = 2usize;
        loop {
            let candidate = format!("{base}-{suffix}");
            if !is_used(&candidate) {
                return candidate;
            }
            suffix += 1;
        }
    }

    /// Compute and syntax-validate all file modifications for the currently staged
    /// combines, error fixes, and links.
    pub fn plan_modifications(&self) -> Result<Vec<FileModification>> {
        let pairs: Vec<(&PendingTx, &ClearingTx)> = self
            .staged
            .iter()
            .map(|&(p, c)| (&self.pending_txs[p], &self.clearings[c]))
            .collect();
        let fixes: Vec<(&PotentialErrorTx, &DirectTx, &str)> = self
            .staged_fixes
            .iter()
            .map(|(e, d, link)| {
                (
                    &self.potential_errors[*e],
                    &self.direct_txs[*d],
                    link.as_str(),
                )
            })
            .collect();
        let links: Vec<(&PotentialErrorTx, &ClearingTx, &str)> = self
            .staged_links
            .iter()
            .map(|(l, c, link)| {
                (
                    &self.linkable_txs[*l],
                    &self.linkable_clearings[*c],
                    link.as_str(),
                )
            })
            .collect();
        build_file_modifications(&pairs, &fixes, &links, &self.file_sources)
    }

    /// Write all staged combines, error fixes, and links to disk after validating every modified file.
    pub fn apply_staged(&self) -> Result<ApplySummary> {
        if self.staged.is_empty() && self.staged_fixes.is_empty() && self.staged_links.is_empty() {
            return Ok(ApplySummary {
                combined_count: 0,
                fixed_count: 0,
                linked_count: 0,
                modified_files: Vec::new(),
            });
        }

        let modifications = self.plan_modifications()?;
        let modified_files = write_modifications(&modifications)?;

        Ok(ApplySummary {
            combined_count: self.staged.len(),
            fixed_count: self.staged_fixes.len(),
            linked_count: self.staged_links.len(),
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

fn combine_payee_and_narration(payee: Option<&str>, narration: &str) -> Option<String> {
    let payee = payee.map(str::trim).filter(|s| !s.is_empty());
    let narration = narration.trim();
    match (payee, narration.is_empty()) {
        (Some(p), false) => Some(format!("{p} - {narration}")),
        (Some(p), true) => Some(p.to_string()),
        (None, false) => Some(narration.to_string()),
        (None, true) => None,
    }
}

fn contains_venmo(text: &str) -> bool {
    text.to_ascii_lowercase().contains("venmo")
}

fn path_filename_contains_venmo(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(contains_venmo)
}

pub(crate) fn is_venmo_transient(tx: &PotentialErrorTx) -> bool {
    contains_venmo(&tx.counterpart_account)
        || contains_venmo(&tx.transient_account)
        || contains_venmo(&tx.narration)
        || tx.payee.as_deref().is_some_and(contains_venmo)
        || path_filename_contains_venmo(&tx.location.path)
}

pub(crate) fn is_venmo_clearing(clearing: &ClearingTx) -> bool {
    contains_venmo(&clearing.narration)
        || clearing.payee.as_deref().is_some_and(contains_venmo)
        || contains_venmo(&clearing.transient_account)
        || contains_venmo(&clearing.cleared_account)
        || path_filename_contains_venmo(&clearing.location.path)
}

/// Return true if either transaction in a duplicate-posting error pair involves Venmo.
pub fn is_venmo_related(error_tx: &PotentialErrorTx, direct_tx: &DirectTx) -> bool {
    is_venmo_transient(error_tx)
        || contains_venmo(&direct_tx.neg_account)
        || contains_venmo(&direct_tx.pos_account)
        || contains_venmo(&direct_tx.narration)
        || direct_tx.payee.as_deref().is_some_and(contains_venmo)
        || path_filename_contains_venmo(&direct_tx.location.path)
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

fn find_shared_keyword_parts(
    primary_narration: &str,
    primary_payee: Option<&str>,
    primary_counterpart: &str,
    other_narration: &str,
    other_payee: Option<&str>,
) -> Option<String> {
    let mut primary_tokens: HashSet<String> = HashSet::new();
    primary_tokens.extend(extract_keywords(primary_narration));
    if let Some(payee) = primary_payee {
        primary_tokens.extend(extract_keywords(payee));
    }
    primary_tokens.extend(extract_keywords(primary_counterpart));

    let mut other_tokens = extract_keywords(other_narration);
    if let Some(payee) = other_payee {
        other_tokens.extend(extract_keywords(payee));
    }

    // Prefer the longest shared keyword (e.g. a check number or org acronym).
    other_tokens
        .into_iter()
        .filter(|tok| primary_tokens.contains(tok))
        .max_by_key(|tok| tok.len())
}

fn find_shared_keyword(primary: &PendingTx, clearing: &ClearingTx) -> Option<String> {
    find_shared_keyword_parts(
        &primary.narration,
        primary.payee.as_deref(),
        primary.counterpart_short_name(),
        &clearing.narration,
        clearing.payee.as_deref(),
    )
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

fn classify_transient_to_clearing(
    transient: &PotentialErrorTx,
    clearing: &ClearingTx,
) -> MatchReason {
    if let Some(deposit_date) = transient.deposit_date {
        let delta = days_between(deposit_date, clearing.date);
        if delta == 0 {
            MatchReason::ExactDepositDate
        } else {
            MatchReason::NearDepositDate(delta)
        }
    } else {
        let delta = days_between(transient.date, clearing.date);
        if delta >= 0 {
            let short_name = transient.counterpart_short_name();
            MatchReason::OnOrAfterTxDate {
                days: delta,
                shared_keyword: find_shared_keyword_parts(
                    &transient.narration,
                    transient.payee.as_deref(),
                    &short_name,
                    &clearing.narration,
                    clearing.payee.as_deref(),
                ),
            }
        } else {
            MatchReason::BeforeTxDate(delta)
        }
    }
}

fn classify_error_match(error_tx: &PotentialErrorTx, direct_tx: &DirectTx) -> MatchReason {
    if let Some(deposit_date) = error_tx.deposit_date {
        let delta = days_between(deposit_date, direct_tx.date);
        if delta == 0 {
            return MatchReason::ExactDepositDate;
        }
    }

    if error_tx.expense_date.is_some() && error_tx.expense_date == direct_tx.expense_date {
        return MatchReason::SameExpenseDate {
            days: days_between(error_tx.date, direct_tx.date),
        };
    }

    if let Some(deposit_date) = error_tx.deposit_date {
        return MatchReason::NearDepositDate(days_between(deposit_date, direct_tx.date));
    }

    let delta = days_between(error_tx.date, direct_tx.date);
    if delta >= 0 {
        let short_name = error_tx.counterpart_short_name();
        MatchReason::OnOrAfterTxDate {
            days: delta,
            shared_keyword: find_shared_keyword_parts(
                &error_tx.narration,
                error_tx.payee.as_deref(),
                &short_name,
                &direct_tx.narration,
                direct_tx.payee.as_deref(),
            ),
        }
    } else {
        MatchReason::BeforeTxDate(delta)
    }
}

struct TransientPairingResult {
    /// Indices of transient transactions that already have a legitimate clearing transaction.
    paired_transients: HashSet<usize>,
    /// Indices of clearing transactions that are already explicitly `^link`ed to a transient transaction.
    linked_clearings: HashSet<usize>,
    /// Indices of clearing transactions that belong to non-combinable transient transactions.
    paired_non_combinable_clearings: HashSet<usize>,
    /// Indices of non-combinable transient transactions paired with a clearing that do NOT yet share a `^link`.
    unlinked_linkable_transients: HashSet<usize>,
    /// Indices of clearing transactions available for linking with `unlinked_linkable_transients`.
    unlinked_linkable_clearings: HashSet<usize>,
}

/// Pair transient transactions with existing clearing transactions.
fn pair_cleared_transients(
    transients: &[PotentialErrorTx],
    clearings: &[ClearingTx],
    combinable_locations: &HashSet<SourceLocation>,
) -> TransientPairingResult {
    let mut paired_transients = HashSet::new();
    let mut used_clearings = HashSet::new();
    let mut linked_clearings = HashSet::new();
    let mut paired_non_combinable_clearings = HashSet::new();
    let mut unlinked_linkable_transients = HashSet::new();
    let mut unlinked_linkable_clearings = HashSet::new();

    // Pass 1: Explicit Beancount ^link matches take priority (already linked!).
    for (t_idx, t) in transients.iter().enumerate() {
        if t.links.is_empty() {
            continue;
        }
        for (c_idx, c) in clearings.iter().enumerate() {
            if used_clearings.contains(&c_idx)
                || c.kind != t.kind
                || c.transient_account != t.transient_account
                || c.amount != t.amount
                || c.currency != t.currency
            {
                continue;
            }
            if t.links.iter().any(|l| c.links.contains(l)) {
                paired_transients.insert(t_idx);
                used_clearings.insert(c_idx);
                linked_clearings.insert(c_idx);
                if !combinable_locations.contains(&t.location) {
                    paired_non_combinable_clearings.insert(c_idx);
                }
                break;
            }
        }
    }

    // Pass 2: Best date-proximity pairing for remaining unlinked transient/clearing pairs.
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct PairingCandidate {
        rank_key: (u8, u8, i64),
        is_non_combinable: u8,
        abs_delta: i64,
        transient_idx: usize,
        clearing_idx: usize,
    }

    let mut candidates: Vec<PairingCandidate> = Vec::new();
    for (t_idx, t) in transients.iter().enumerate() {
        if paired_transients.contains(&t_idx) {
            continue;
        }
        let is_non_combinable = u8::from(!combinable_locations.contains(&t.location));
        for (c_idx, c) in clearings.iter().enumerate() {
            if used_clearings.contains(&c_idx)
                || c.kind != t.kind
                || c.transient_account != t.transient_account
                || c.amount != t.amount
                || c.currency != t.currency
            {
                continue;
            }
            let near_deposit = t
                .deposit_date
                .is_some_and(|dd| days_between(dd, c.date).abs() <= 14);
            let delta = days_between(t.date, c.date);
            let near_tx = (-7..=90).contains(&delta);
            if !near_deposit && !near_tx {
                continue;
            }
            let reason = classify_transient_to_clearing(t, c);
            // Tie-breaker: prefer combinable transactions (0) over non-combinable (1)
            // on exact rank ties so ambiguous clearings aren't hidden from donor combines.
            candidates.push(PairingCandidate {
                rank_key: reason.rank_key(),
                is_non_combinable,
                abs_delta: delta.abs(),
                transient_idx: t_idx,
                clearing_idx: c_idx,
            });
        }
    }

    candidates.sort_unstable();
    for cand in candidates {
        if paired_transients.contains(&cand.transient_idx)
            || used_clearings.contains(&cand.clearing_idx)
        {
            continue;
        }
        paired_transients.insert(cand.transient_idx);
        used_clearings.insert(cand.clearing_idx);
        if cand.is_non_combinable == 1 {
            paired_non_combinable_clearings.insert(cand.clearing_idx);
            unlinked_linkable_transients.insert(cand.transient_idx);
            unlinked_linkable_clearings.insert(cand.clearing_idx);
        }
    }

    TransientPairingResult {
        paired_transients,
        linked_clearings,
        paired_non_combinable_clearings,
        unlinked_linkable_transients,
        unlinked_linkable_clearings,
    }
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

    // Only pending income/donations are combinable; outstanding expenses/payments
    // are always kept as two separate linked transactions.
    let counterpart_account = match kind {
        CombineKind::PendingIncome => {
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
        CombineKind::OutstandingPayment => return None,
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
        deposit_date: extract_date_meta(tx, "deposit-date"),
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

fn extract_potential_error_source(
    tx: &Transaction,
    location: &SourceLocation,
    raw_text: &str,
    account_filter: Option<&str>,
) -> Option<PotentialErrorTx> {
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
    let transient_amt = resolve_posting_amount(&tx.postings, transient_idx)?;

    match kind {
        CombineKind::PendingIncome => {
            if transient_amt.number <= Decimal::ZERO {
                return None;
            }
        }
        CombineKind::OutstandingPayment => {
            if transient_amt.number >= Decimal::ZERO {
                return None;
            }
        }
    }

    // Collect non-transient counterpart postings with the opposite sign to the transient posting.
    let mut opposite_postings: Vec<(String, Decimal)> = Vec::new();
    for (i, p) in tx.postings.iter().enumerate() {
        if i == transient_idx {
            continue;
        }
        if classify_transient_account(p.value.account.as_str(), None).is_some() {
            continue;
        }
        let Some(amt) = resolve_posting_amount(&tx.postings, i) else {
            continue;
        };
        if amt.currency != transient_amt.currency {
            continue;
        }
        let is_opposite = match kind {
            CombineKind::PendingIncome => amt.number < Decimal::ZERO,
            CombineKind::OutstandingPayment => amt.number > Decimal::ZERO,
        };
        if is_opposite {
            opposite_postings.push((p.value.account.to_string(), amt.number));
        }
    }

    let counterpart_account = opposite_postings
        .iter()
        .find(|(_, num)| *num == -transient_amt.number)
        .map(|(acct, _)| acct.clone())
        .or_else(|| {
            if opposite_postings.len() == 1 {
                Some(opposite_postings[0].0.clone())
            } else {
                None
            }
        })?;

    Some(PotentialErrorTx {
        id: 0,
        kind,
        date: tx.date,
        deposit_date: extract_date_meta(tx, "deposit-date"),
        expense_date: extract_date_meta(tx, "expense-date"),
        payee: tx.payee.as_ref().map(|p| p.to_string()),
        narration: tx.narration.to_string(),
        counterpart_account,
        transient_account: tx.postings[transient_idx].value.account.to_string(),
        amount: transient_amt.number.abs(),
        currency: transient_amt.currency.to_string(),
        links: tx.links.iter().map(|l| l.to_string()).collect(),
        location: location.clone(),
        raw_text: raw_text.to_string(),
    })
}

fn extract_direct_tx(
    tx: &Transaction,
    location: &SourceLocation,
    raw_text: &str,
) -> Option<DirectTx> {
    if tx.postings.len() != 2 {
        return None;
    }

    let a0 = tx.postings[0].value.account.as_str();
    let a1 = tx.postings[1].value.account.as_str();
    if a0 == a1
        || classify_transient_account(a0, None).is_some()
        || classify_transient_account(a1, None).is_some()
    {
        return None;
    }

    if !a0.starts_with("Assets:") && !a1.starts_with("Assets:") {
        return None;
    }

    let amt0 = resolve_posting_amount(&tx.postings, 0)?;
    let amt1 = resolve_posting_amount(&tx.postings, 1)?;
    if amt0.number == Decimal::ZERO
        || amt0.number != -amt1.number
        || amt0.currency != amt1.currency
    {
        return None;
    }

    let (neg_idx, pos_idx) = if amt0.number < Decimal::ZERO {
        (0, 1)
    } else {
        (1, 0)
    };

    let neg_posting_rel_offset = tx.postings[neg_idx]
        .span
        .start
        .checked_sub(location.span.start);
    let pos_posting_rel_offset = tx.postings[pos_idx]
        .span
        .start
        .checked_sub(location.span.start);
    let first_posting_rel_offset = tx
        .postings
        .first()
        .and_then(|p| p.span.start.checked_sub(location.span.start));

    Some(DirectTx {
        id: 0,
        date: tx.date,
        expense_date: extract_date_meta(tx, "expense-date"),
        payee: tx.payee.as_ref().map(|p| p.to_string()),
        narration: tx.narration.to_string(),
        neg_account: tx.postings[neg_idx].value.account.to_string(),
        pos_account: tx.postings[pos_idx].value.account.to_string(),
        amount: amt0.number.abs(),
        currency: amt0.currency.to_string(),
        links: tx.links.iter().map(|l| l.to_string()).collect(),
        location: location.clone(),
        raw_text: raw_text.to_string(),
        neg_posting_rel_offset,
        pos_posting_rel_offset,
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

    let first_posting_rel_offset = tx
        .postings
        .first()
        .and_then(|p| p.span.start.checked_sub(location.span.start));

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
        links: tx.links.iter().map(|l| l.to_string()).collect(),
        location: location.clone(),
        raw_text: raw_text.to_string(),
        first_posting_rel_offset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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

        // 5 pending income transactions remain combinable; 2 outstanding expenses are linkable only.
        assert_eq!(ws.pending_txs.len(), 5);
        // 4 deposit clearings for combines; 2 check clearings for separate linking.
        assert_eq!(ws.clearings.len(), 4);
        assert_eq!(ws.linkable_txs.len(), 2);
        assert_eq!(ws.linkable_clearings.len(), 2);

        // First linkable transaction chronologically: AFSC outstanding check ($150) on 2026-09-30.
        let afsc = &ws.linkable_txs[0];
        assert_eq!(afsc.kind, CombineKind::OutstandingPayment);
        assert_eq!(afsc.counterpart_account, "Expenses:ContributionsToOthers:AFSC");
        assert_eq!(afsc.amount, Decimal::from(150));
        let afsc_cands = ws.link_candidates_for(afsc.id);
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
    fn test_render_linked_outstanding_check_keeps_transactions_separate() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");

        let afsc = &ws.linkable_txs[0];
        let clearing_id = ws.link_candidates_for(afsc.id)[0].clearing_id;
        let linked = ws
            .preview_link(afsc.id, clearing_id)
            .expect("should preview linked outstanding check");

        assert_eq!(linked.link, "payment-2026-09-30");
        assert!(!linked.added_venmo_description);

        let expected_expense = "\
2026-09-30 * \"AFSC annual contribution FY26, bill pay confirmation number 7B31XO33\" #cleared ^payment-2026-09-30
  Expenses:ContributionsToOthers:AFSC 150 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -150 USD";
        let expected_clearing = "\
2026-10-06 * \"AFSC cleared, 5/3 Online Pymt to American F- ACCT\" #cleared ^payment-2026-09-30
  Assets:OperatingFund:FifthThirdBank:Checking -150 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking 150 USD";
        assert_eq!(linked.transient_tx, expected_expense);
        assert_eq!(linked.linked_clearing_tx, expected_clearing);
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
    fn test_apply_staged_outstanding_check_links_and_reloads() {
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
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
        assert_eq!(ws.linkable_txs.len(), 1);
        assert_eq!(ws.linkable_clearings.len(), 1);

        let cid = ws.link_candidates_for(0)[0].clearing_id;
        let link = ws.stage_link(0, cid).unwrap();
        assert_eq!(link, "payment-2026-09-30");
        let summary = ws.apply_staged().unwrap();
        assert_eq!(summary.combined_count, 0);
        assert_eq!(summary.linked_count, 1);

        let updated = fs::read_to_string(&file).unwrap();
        let expected = "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:ContributionsToOthers:AFSC USD

2026-09-30 * \"AFSC annual contribution FY26, bill pay confirmation number 7B31XO33\" #cleared ^payment-2026-09-30
  Expenses:ContributionsToOthers:AFSC 150 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -150 USD

2026-10-06 * \"AFSC cleared, 5/3 Online Pymt to American F- ACCT\" #cleared ^payment-2026-09-30
  Assets:OperatingFund:FifthThirdBank:Checking -150 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking 150 USD
";
        assert_eq!(updated, expected);

        ws.reload().unwrap();
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
        assert!(ws.linkable_txs.is_empty());
        assert!(ws.linkable_clearings.is_empty());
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

        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
        assert_eq!(ws.linkable_txs.len(), 2);
        assert_eq!(ws.linkable_clearings.len(), 2);
        assert!(
            ws.linkable_txs
                .iter()
                .all(|t| t.kind == CombineKind::OutstandingPayment)
        );
    }

    #[test]
    fn test_detects_and_fixes_pending_asset_transfer_duplicate_error() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("venmo_transfer.beancount");
        let original = "\
2026-01-01 open Assets:OperatingFund:Venmo:Balance USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD

2026-10-26 * \"transfer\" #cleared
  deposit-date: 2026-10-28
  Assets:OperatingFund:Venmo:Balance     -294.10 USD
  Assets:OperatingFund:FifthThirdBank:PendingChecking 294.10 USD

2026-10-28 * \"venmo transfer\"
  Assets:OperatingFund:Venmo:Balance         -294.10 USD
  Assets:OperatingFund:FifthThirdBank:Checking 294.10 USD
";
        fs::write(&file, original).unwrap();

        let mut ws = CombineWorkspace::from_beancount(file.clone(), None).unwrap();
        // Asset-to-asset transfer must NOT appear as a combinable pending transaction.
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
        assert_eq!(ws.potential_errors.len(), 1);

        let err = &ws.potential_errors[0];
        assert_eq!(err.kind, CombineKind::PendingIncome);
        assert_eq!(err.counterpart_account, "Assets:OperatingFund:Venmo:Balance");
        assert_eq!(err.counterpart_short_name(), "Venmo:Balance");
        assert_eq!(
            err.transient_account,
            "Assets:OperatingFund:FifthThirdBank:PendingChecking"
        );

        let cands = ws.error_candidates_for(err.id);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].reason, MatchReason::ExactDepositDate);

        let link = ws.stage_fix(err.id, cands[0].direct_id).unwrap();
        assert_eq!(link, "venmo-2026-10-26");
        assert_eq!(ws.staged_count(), 1);
        assert_eq!(ws.staged_fix_count(), 1);
        assert_eq!(ws.staged_combine_count(), 0);

        let summary = ws.apply_staged().unwrap();
        assert_eq!(summary.combined_count, 0);
        assert_eq!(summary.fixed_count, 1);
        assert_eq!(summary.modified_files.len(), 1);

        let updated = fs::read_to_string(&file).unwrap();
        let expected = "\
2026-01-01 open Assets:OperatingFund:Venmo:Balance USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD

2026-10-26 * \"transfer\" #cleared ^venmo-2026-10-26
  deposit-date: 2026-10-28
  Assets:OperatingFund:Venmo:Balance     -294.10 USD
  Assets:OperatingFund:FifthThirdBank:PendingChecking 294.10 USD

2026-10-28 * \"venmo transfer\" ^venmo-2026-10-26
  venmo-description: \"transfer\"
  Assets:OperatingFund:FifthThirdBank:PendingChecking  -294.10 USD
  Assets:OperatingFund:FifthThirdBank:Checking 294.10 USD
";
        assert_eq!(updated, expected);

        // Reloading after the fix reports zero errors and zero combinable transactions.
        ws.reload().unwrap();
        assert!(ws.potential_errors.is_empty());
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
    }

    #[test]
    fn test_detects_and_fixes_venmo_outstanding_expense_duplicate_error_without_combining() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("ledger.beancount");
        let original = "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:FacilitiesCoordinator:EslerKyr USD

2026-12-10 * \"facilities coordinator, november 2026, fy27, 5 * $74.26, paid via venmo\"
  expense-date: 2026-11-30
  Expenses:FacilitiesCoordinator:EslerKyr              371.30 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -371.30 USD

2026-12-11 * \"Web Initiated Payment At Venmo Payment XXXXXXXXX4431 121126\"
  expense-date: 2026-11-30
  Assets:OperatingFund:FifthThirdBank:Checking -371.30 USD
  Expenses:FacilitiesCoordinator:EslerKyr       371.30 USD
";
        fs::write(&file, original).unwrap();

        let mut ws = CombineWorkspace::from_beancount(file.clone(), None).unwrap();
        // Venmo outstanding payment must NOT appear as a combinable pending transaction.
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
        assert_eq!(ws.potential_errors.len(), 1);

        let err = &ws.potential_errors[0];
        assert_eq!(err.kind, CombineKind::OutstandingPayment);
        assert_eq!(
            err.counterpart_account,
            "Expenses:FacilitiesCoordinator:EslerKyr"
        );

        let cands = ws.error_candidates_for(err.id);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].reason, MatchReason::SameExpenseDate { days: 1 });

        let link = ws.stage_fix(err.id, cands[0].direct_id).unwrap();
        assert_eq!(link, "venmo-2026-12-10");

        let summary = ws.apply_staged().unwrap();
        assert_eq!(summary.combined_count, 0);
        assert_eq!(summary.fixed_count, 1);

        let updated = fs::read_to_string(&file).unwrap();
        let expected = "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:FacilitiesCoordinator:EslerKyr USD

2026-12-10 * \"facilities coordinator, november 2026, fy27, 5 * $74.26, paid via venmo\" ^venmo-2026-12-10
  expense-date: 2026-11-30
  Expenses:FacilitiesCoordinator:EslerKyr              371.30 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -371.30 USD

2026-12-11 * \"Web Initiated Payment At Venmo Payment XXXXXXXXX4431 121126\" ^venmo-2026-12-10
  expense-date: 2026-11-30
  venmo-description: \"facilities coordinator, november 2026, fy27, 5 * $74.26, paid via venmo\"
  Assets:OperatingFund:FifthThirdBank:Checking -371.30 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking  371.30 USD
";
        assert_eq!(updated, expected);

        // Even after fixing, Venmo payment stays separate and is NOT offered for combining.
        ws.reload().unwrap();
        assert!(ws.potential_errors.is_empty());
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
    }

    #[test]
    fn test_already_cleared_transfer_not_flagged_against_later_direct_transfer() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("no_false_positive.beancount");
        fs::write(
            &file,
            "\
2026-01-01 open Assets:OperatingFund:Venmo:Balance USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD

; Properly cleared transfer in September:
2026-09-10 * \"transfer\" #cleared
  deposit-date: 2026-09-12
  Assets:OperatingFund:Venmo:Balance -100 USD
  Assets:OperatingFund:FifthThirdBank:PendingChecking 100 USD

2026-09-12 * \"venmo transfer\"
  Assets:OperatingFund:FifthThirdBank:PendingChecking -100 USD
  Assets:OperatingFund:FifthThirdBank:Checking 100 USD

; Unrelated direct instant transfer in October:
2026-10-05 * \"venmo instant transfer\"
  Assets:OperatingFund:Venmo:Balance -100 USD
  Assets:OperatingFund:FifthThirdBank:Checking 100 USD
",
        )
        .unwrap();

        let ws = CombineWorkspace::from_beancount(file, None).unwrap();
        assert!(ws.potential_errors.is_empty());
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
    }

    #[test]
    fn test_mismatched_expense_date_not_flagged_as_duplicate() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("different_month.beancount");
        fs::write(
            &file,
            "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:FacilitiesCoordinator:EslerKyr USD

2026-12-10 * \"facilities coordinator, november 2026, paid via venmo\"
  expense-date: 2026-11-30
  Expenses:FacilitiesCoordinator:EslerKyr 371.30 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -371.30 USD

2026-11-11 * \"Web Initiated Payment At Venmo\"
  expense-date: 2026-10-31
  Assets:OperatingFund:FifthThirdBank:Checking -371.30 USD
  Expenses:FacilitiesCoordinator:EslerKyr 371.30 USD
",
        )
        .unwrap();

        let ws = CombineWorkspace::from_beancount(file, None).unwrap();
        assert!(ws.potential_errors.is_empty());
    }

    #[test]
    fn test_donor_duplicate_posting_error_becomes_combinable_after_fix() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("donor_error.beancount");
        fs::write(
            &file,
            "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Income:Donor:LiangJulie USD

2026-10-23 * \"check # ***2325\"
  deposit-date: 2026-10-30
  Income:Donor:LiangJulie -20 USD
  Assets:OperatingFund:FifthThirdBank:PendingChecking 20 USD

2026-10-30 * \"mobile deposit\"
  Income:Donor:LiangJulie -20 USD
  Assets:OperatingFund:FifthThirdBank:Checking 20 USD
",
        )
        .unwrap();

        let mut ws = CombineWorkspace::from_beancount(file.clone(), None).unwrap();
        assert_eq!(ws.potential_errors.len(), 1);
        assert_eq!(ws.pending_txs.len(), 1);
        assert!(ws.clearings.is_empty());

        let direct_id = ws.error_candidates_for(0)[0].direct_id;
        let link = ws.stage_fix(0, direct_id).unwrap();
        assert_eq!(link, "deposit-2026-10-23");

        // Non-Venmo fix should NOT add `venmo-description:`.
        let preview = ws.preview_error_fix(0, direct_id).unwrap();
        assert!(!preview.added_venmo_description);
        assert!(!preview.fixed_direct_tx.contains("venmo-description:"));

        ws.apply_staged().unwrap();
        ws.reload().unwrap();

        // Now it is a valid pending income + clearing pair ready to combine.
        assert!(ws.potential_errors.is_empty());
        assert_eq!(ws.pending_txs.len(), 1);
        assert_eq!(ws.clearings.len(), 1);
        assert_eq!(ws.auto_stage_exact_matches(), 1);
    }

    #[test]
    fn test_link_allocation_avoids_collisions_with_existing_and_staged_links() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("link_collisions.beancount");
        fs::write(
            &file,
            "\
2026-01-01 open Assets:OperatingFund:Venmo:Balance USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Expenses:Misc USD

2026-10-26 * \"unrelated\" ^venmo-2026-10-26
  Expenses:Misc 1 USD
  Assets:OperatingFund:FifthThirdBank:Checking -1 USD

2026-10-26 * \"transfer 1\"
  deposit-date: 2026-10-28
  Assets:OperatingFund:Venmo:Balance -100 USD
  Assets:OperatingFund:FifthThirdBank:PendingChecking 100 USD

2026-10-28 * \"venmo transfer 1\"
  Assets:OperatingFund:Venmo:Balance -100 USD
  Assets:OperatingFund:FifthThirdBank:Checking 100 USD

2026-10-26 * \"transfer 2\"
  deposit-date: 2026-10-29
  Assets:OperatingFund:Venmo:Balance -200 USD
  Assets:OperatingFund:FifthThirdBank:PendingChecking 200 USD

2026-10-29 * \"venmo transfer 2\"
  Assets:OperatingFund:Venmo:Balance -200 USD
  Assets:OperatingFund:FifthThirdBank:Checking 200 USD
",
        )
        .unwrap();

        let mut ws = CombineWorkspace::from_beancount(file.clone(), None).unwrap();
        assert_eq!(ws.potential_errors.len(), 2);

        let d0 = ws.error_candidates_for(0)[0].direct_id;
        let d1 = ws.error_candidates_for(1)[0].direct_id;
        let link0 = ws.stage_fix(0, d0).unwrap();
        let link1 = ws.stage_fix(1, d1).unwrap();
        assert_eq!(link0, "venmo-2026-10-26-2");
        assert_eq!(link1, "venmo-2026-10-26-3");

        let summary = ws.apply_staged().unwrap();
        assert_eq!(summary.fixed_count, 2);

        ws.reload().unwrap();
        assert!(ws.potential_errors.is_empty());
    }

    #[test]
    fn test_outstanding_asset_to_asset_transfer_not_combined_and_error_detected() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("asset_check.beancount");
        fs::write(
            &file,
            "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Assets:OperatingFund:Savings USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD

2026-10-26 * \"transfer check to savings\"
  Assets:OperatingFund:Savings 500 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -500 USD

2026-10-29 * \"check #1042\"
  Assets:OperatingFund:FifthThirdBank:Checking -500 USD
  Assets:OperatingFund:Savings 500 USD
",
        )
        .unwrap();

        let mut ws = CombineWorkspace::from_beancount(file.clone(), None).unwrap();
        // Asset-to-asset via OutstandingChecking must not be combined.
        assert!(ws.pending_txs.is_empty());
        assert_eq!(ws.potential_errors.len(), 1);

        let d0 = ws.error_candidates_for(0)[0].direct_id;
        let link = ws.stage_fix(0, d0).unwrap();
        assert_eq!(link, "transfer-2026-10-26");

        ws.apply_staged().unwrap();
        let updated = fs::read_to_string(&file).unwrap();
        assert!(updated.contains("Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking 500 USD"));
        assert!(!updated.contains("venmo-description:"));

        ws.reload().unwrap();
        assert!(ws.potential_errors.is_empty());
        assert!(ws.pending_txs.is_empty());
    }

    #[test]
    fn test_venmo_file_and_venmo_clearing_are_not_combined() {
        let dir = tempdir().unwrap();
        let main_file = dir.path().join("main.beancount");
        let venmo_file = dir.path().join("venmo.beancount");
        let bank_file = dir.path().join("fifththird.beancount");

        fs::write(
            &main_file,
            "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:CommunityCareFund USD
include \"venmo.beancount\"
include \"fifththird.beancount\"
",
        )
        .unwrap();

        // Narration does not mention "venmo", but the transaction lives in venmo.beancount.
        fs::write(
            &venmo_file,
            "\
2026-10-30 * \"NFM community care\"
  Expenses:CommunityCareFund 840 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -840 USD

2026-12-10 * \"MMC-CCF\"
  Expenses:CommunityCareFund 26.43 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -26.43 USD
",
        )
        .unwrap();

        fs::write(
            &bank_file,
            "\
2026-11-02 * \"Web Initiated Payment At Venmo Payment XXXXXXXXX0249 110226\"
  Assets:OperatingFund:FifthThirdBank:Checking -840.00 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking 840.00 USD

2026-12-11 * \"Web Initiated Payment At Venmo Payment XXXXXXXXX0249 121126\"
  Assets:OperatingFund:FifthThirdBank:Checking -26.43 USD
  Expenses:CommunityCareFund 26.43 USD
",
        )
        .unwrap();

        let mut ws = CombineWorkspace::from_beancount(main_file, None).unwrap();
        // Neither transaction in venmo.beancount should be offered for combining.
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
        // The $26.43 duplicate is flagged as an error, and the $840 unlinked pair is linkable.
        assert_eq!(ws.potential_errors.len(), 1);
        assert_eq!(ws.potential_errors[0].narration, "MMC-CCF");
        assert_eq!(ws.linkable_txs.len(), 1);
        assert_eq!(ws.linkable_txs[0].narration, "NFM community care");

        // Stage both the $26.43 fix and the $840 separate link in one batch.
        let direct_id = ws.error_candidates_for(0)[0].direct_id;
        let fix_link = ws.stage_fix(0, direct_id).unwrap();
        assert_eq!(fix_link, "venmo-2026-12-10");

        let link_clearing_id = ws.link_candidates_for(0)[0].clearing_id;
        let pair_link = ws.stage_link(0, link_clearing_id).unwrap();
        assert_eq!(pair_link, "venmo-2026-10-30");

        let summary = ws.apply_staged().unwrap();
        assert_eq!(summary.combined_count, 0);
        assert_eq!(summary.fixed_count, 1);
        assert_eq!(summary.linked_count, 1);

        let updated_venmo = fs::read_to_string(&venmo_file).unwrap();
        assert!(updated_venmo.contains("2026-10-30 * \"NFM community care\" ^venmo-2026-10-30"));
        assert!(updated_venmo.contains("2026-12-10 * \"MMC-CCF\" ^venmo-2026-12-10"));

        let updated_bank = fs::read_to_string(&bank_file).unwrap();
        assert!(updated_bank.contains(
            "2026-11-02 * \"Web Initiated Payment At Venmo Payment XXXXXXXXX0249 110226\" ^venmo-2026-10-30"
        ));
        assert!(updated_bank.contains("venmo-description: \"NFM community care\""));
        assert!(updated_bank.contains("venmo-description: \"MMC-CCF\""));
        assert!(updated_bank.contains("Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking 26.43 USD"));

        ws.reload().unwrap();
        assert!(ws.potential_errors.is_empty());
        assert!(ws.linkable_txs.is_empty());
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
    }

    #[test]
    fn test_venmo_clearing_not_offered_for_outstanding_combine_in_other_files() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("ledger.beancount");
        fs::write(
            &file,
            "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:CommunityCareFund USD

2026-10-30 * \"NFM community care\"
  expense-date: 2026-10-15
  Expenses:CommunityCareFund 840 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -840 USD

2026-11-02 * \"Web Initiated Payment At Venmo Payment XXXXXXXXX0249 110226\"
  Assets:OperatingFund:FifthThirdBank:Checking -840.00 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking 840.00 USD
",
        )
        .unwrap();

        let mut ws = CombineWorkspace::from_beancount(file.clone(), None).unwrap();
        // Both the Venmo clearing and the OutstandingPayment paired with it are excluded from combining,
        // and surfaced as a linkable pair instead.
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
        assert!(ws.potential_errors.is_empty());
        assert_eq!(ws.linkable_txs.len(), 1);

        let cid = ws.link_candidates_for(0)[0].clearing_id;
        let link = ws.stage_link(0, cid).unwrap();
        assert_eq!(link, "venmo-2026-10-30");
        ws.apply_staged().unwrap();

        let updated = fs::read_to_string(&file).unwrap();
        let expected = "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:CommunityCareFund USD

2026-10-30 * \"NFM community care\" ^venmo-2026-10-30
  expense-date: 2026-10-15
  Expenses:CommunityCareFund 840 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -840 USD

2026-11-02 * \"Web Initiated Payment At Venmo Payment XXXXXXXXX0249 110226\" ^venmo-2026-10-30
  expense-date: 2026-10-15
  venmo-description: \"NFM community care\"
  Assets:OperatingFund:FifthThirdBank:Checking -840.00 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking 840.00 USD
";
        assert_eq!(updated, expected);

        ws.reload().unwrap();
        assert!(ws.linkable_txs.is_empty());
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
    }

    #[test]
    fn test_ambiguous_and_late_outstanding_checks_appear_as_linkable() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("ambiguous_checks.beancount");
        fs::write(
            &file,
            "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:Utilities:Electric USD

; Two $150 checks, only one $150 clearing (over 90 days after the first check).
2026-01-01 * \"check # 1001\"
  Expenses:Utilities:Electric 150 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -150 USD

2026-05-01 * \"check # 1002\"
  Expenses:Utilities:Electric 150 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -150 USD

2026-05-05 * \"Check # 1001\"
  Assets:OperatingFund:FifthThirdBank:Checking -150 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking 150 USD
",
        )
        .unwrap();

        let ws = CombineWorkspace::from_beancount(file, None).unwrap();
        assert!(ws.pending_txs.is_empty());
        assert!(ws.clearings.is_empty());
        assert_eq!(ws.linkable_txs.len(), 2);
        assert_eq!(ws.linkable_clearings.len(), 1);
        assert_eq!(ws.link_candidates_for(0).len(), 1);
        assert_eq!(ws.link_candidates_for(1).len(), 1);
    }
}
