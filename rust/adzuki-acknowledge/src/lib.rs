use adzuki_edit::{
    EditBatch, LoadedLedger, extract_date_meta, resolve_posting_amount, write_modifications,
};
use anyhow::{Result, bail};
use rustledger_core::{MetaValue, NaiveDate, Open, directive::Directive, position::Position};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

pub mod email;

pub use adzuki_edit::{FileModification, SourceLocation, add_tag_to_transaction, short_path};

pub const ACKNOWLEDGED_TAG: &str = "acknowledged";

/// A Beancount transaction directive containing one or more unacknowledged
/// `Income:Donor:*` postings, tracked with its exact source location so
/// `#acknowledged` can be written back to its source file.
#[derive(Debug, Clone)]
pub struct DonationTransaction {
    pub id: usize,
    /// Transaction date on the directive header.
    pub tx_date: NaiveDate,
    /// Effective donation date (`donation-date` metadata if present, otherwise `tx_date`).
    pub date: NaiveDate,
    pub payee: Option<String>,
    pub narration: String,
    pub location: SourceLocation,
    pub raw_text: String,
}

#[derive(Debug, Clone)]
pub struct Acknowledgement {
    pub name: String,
    pub email: Option<String>,
    pub donations: Vec<Donation>,
}

#[derive(Debug, Clone)]
pub struct Donation {
    pub tx_id: usize,
    pub date: NaiveDate,
    pub amount: Box<Position>,
    pub narration: String,
    pub location: SourceLocation,
}

/// Summary returned after writing staged `#acknowledged` tags to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplySummary {
    pub acknowledged_count: usize,
    pub modified_files: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct Acknowledgements {
    pub root_path: PathBuf,
    pub acknowledgements: HashMap<String, Acknowledgement>,
    pub transactions: Vec<DonationTransaction>,
    pub file_sources: HashMap<usize, (PathBuf, String)>,
    /// Staged `tx_id`s awaiting `#acknowledged` write.
    staged: HashSet<usize>,
}

fn extract_name(open: &Open) -> String {
    match open.meta.get("name") {
        Some(MetaValue::String(name)) => name.to_owned(),
        _ => open.account.to_string(),
    }
}

fn format_email_address(name: &str, email: &str) -> String {
    let needs_quotes = name.chars().any(|c| "()<>[]:;@\\,.\"".contains(c));
    if needs_quotes {
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{}\" <{}>", escaped, email)
    } else {
        format!("{} <{}>", name, email)
    }
}

fn extract_email(name: &str, open: &Open) -> Option<String> {
    match open.meta.get("email") {
        Some(MetaValue::String(email)) => Some(format_email_address(name, email)),
        _ => None,
    }
}

fn extract_donors(ledger: &LoadedLedger) -> HashMap<String, Acknowledgement> {
    let mut donors = HashMap::new();
    for directive in &ledger.load_result.directives {
        if let Directive::Open(open) = &directive.value
            && open.account.starts_with("Income:Donor:")
        {
            let account = open.account.to_string();
            donors.entry(account).or_insert_with(|| {
                let name = extract_name(open);
                let email = extract_email(&name, open);
                Acknowledgement {
                    name,
                    email,
                    donations: vec![],
                }
            });
        }
    }
    donors
}

impl Acknowledgements {
    /// Construct an empty workspace (useful for tests or initial placeholders).
    pub fn empty() -> Self {
        Self {
            root_path: PathBuf::new(),
            acknowledgements: HashMap::new(),
            transactions: Vec::new(),
            file_sources: HashMap::new(),
            staged: HashSet::new(),
        }
    }

    /// Load a Beancount ledger (including `include`d files) and collect all
    /// unacknowledged `Income:Donor:*` donations along with their source spans.
    pub fn from_beancount(path: PathBuf) -> Result<Self> {
        let ledger = LoadedLedger::load(&path)?;
        let mut acknowledgements = extract_donors(&ledger);
        let mut transactions = Vec::new();

        for spanned in &ledger.load_result.directives {
            let Directive::Transaction(tx) = &spanned.value else {
                continue;
            };
            if tx.tags.iter().any(|t| t.as_str() == ACKNOWLEDGED_TAG) {
                continue;
            }

            if !tx
                .postings
                .iter()
                .any(|p| p.value.account.starts_with("Income:Donor:"))
            {
                continue;
            }

            let Some((location, raw_text)) =
                ledger.directive_location_and_raw(spanned.file_id as usize, spanned.span)
            else {
                continue;
            };

            let effective_date = extract_date_meta(tx, "donation-date").unwrap_or(tx.date);
            let tx_id = transactions.len();
            transactions.push(DonationTransaction {
                id: tx_id,
                tx_date: tx.date,
                date: effective_date,
                payee: tx.payee.as_ref().map(|p| p.to_string()),
                narration: tx.narration.to_string(),
                location: location.clone(),
                raw_text,
            });

            for (idx, spanned_posting) in tx.postings.iter().enumerate() {
                let posting = &spanned_posting.value;
                let account = posting.account.as_str();
                if !account.starts_with("Income:Donor:") {
                    continue;
                }
                let Some(units) = resolve_posting_amount(&tx.postings, idx) else {
                    bail!(
                        "Could not resolve posting amount for {} at {}:{}",
                        account,
                        location.path.display(),
                        location.line
                    );
                };
                let position = Position::from_posting(&units, posting.cost.as_deref(), tx.date);

                match acknowledgements.get_mut(account) {
                    Some(acknowledgement) => {
                        acknowledgement.donations.push(Donation {
                            tx_id,
                            date: effective_date,
                            amount: Box::new(position),
                            narration: tx.narration.to_string(),
                            location: location.clone(),
                        });
                    }
                    None => {
                        bail!("Missing metadata for account {account}");
                    }
                }
            }
        }

        // Remove donors with no unacknowledged donations and sort each donor's
        // donations chronologically (breaking ties by source file & line).
        acknowledgements.retain(|_, value| !value.donations.is_empty());
        for ack in acknowledgements.values_mut() {
            ack.donations.sort_by(|a, b| {
                (a.date, &a.location.path, a.location.line).cmp(&(
                    b.date,
                    &b.location.path,
                    b.location.line,
                ))
            });
        }

        Ok(Self {
            root_path: path,
            acknowledgements,
            transactions,
            file_sources: ledger.file_sources,
            staged: HashSet::new(),
        })
    }

    /// Reload the ledger from disk, clearing all staged acknowledgements.
    pub fn reload(&mut self) -> Result<()> {
        let reloaded = Self::from_beancount(self.root_path.clone())?;
        *self = reloaded;
        Ok(())
    }

    pub fn is_staged(&self, tx_id: usize) -> bool {
        self.staged.contains(&tx_id)
    }

    pub fn staged_count(&self) -> usize {
        self.staged.len()
    }

    pub fn total_transaction_count(&self) -> usize {
        self.transactions.len()
    }

    /// Return the unique transaction IDs associated with `account`, preserving
    /// chronological donation order.
    pub fn donor_tx_ids(&self, account: &str) -> Vec<usize> {
        let Some(ack) = self.acknowledgements.get(account) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut ids = Vec::new();
        for donation in &ack.donations {
            if seen.insert(donation.tx_id) {
                ids.push(donation.tx_id);
            }
        }
        ids
    }

    /// Return `(staged, total)` unique transaction counts for `account`.
    pub fn donor_tx_counts(&self, account: &str) -> (usize, usize) {
        let Some(ack) = self.acknowledgements.get(account) else {
            return (0, 0);
        };
        let mut seen = HashSet::new();
        let mut total = 0;
        let mut staged = 0;
        for donation in &ack.donations {
            if seen.insert(donation.tx_id) {
                total += 1;
                if self.is_staged(donation.tx_id) {
                    staged += 1;
                }
            }
        }
        (staged, total)
    }

    pub fn donor_staged_count(&self, account: &str) -> usize {
        self.donor_tx_counts(account).0
    }

    pub fn is_donor_fully_staged(&self, account: &str) -> bool {
        let (staged, total) = self.donor_tx_counts(account);
        total > 0 && staged == total
    }

    /// Format the amount(s) donated by `account` in `tx_id` for UI display.
    pub fn donor_amount_summary_for_tx(&self, account: &str, tx_id: usize) -> String {
        let Some(ack) = self.acknowledgements.get(account) else {
            return String::new();
        };
        ack.donations
            .iter()
            .filter(|d| d.tx_id == tx_id)
            .map(|d| email::render_amount(&d.amount.units))
            .collect::<Vec<_>>()
            .join(" + ")
    }

    /// Stage a transaction to be tagged with `#acknowledged`. Returns `true` if
    /// it was newly staged.
    pub fn stage_transaction(&mut self, tx_id: usize) -> Result<bool> {
        if tx_id >= self.transactions.len() {
            bail!("Invalid transaction id {tx_id}");
        }
        Ok(self.staged.insert(tx_id))
    }

    /// Remove a transaction from the staged set. Returns `true` if it was staged.
    pub fn unstage_transaction(&mut self, tx_id: usize) -> bool {
        self.staged.remove(&tx_id)
    }

    /// Toggle whether `tx_id` is staged. Returns the new staged state.
    pub fn toggle_transaction(&mut self, tx_id: usize) -> Result<bool> {
        if tx_id >= self.transactions.len() {
            bail!("Invalid transaction id {tx_id}");
        }
        if self.staged.contains(&tx_id) {
            self.staged.remove(&tx_id);
            Ok(false)
        } else {
            self.staged.insert(tx_id);
            Ok(true)
        }
    }

    /// Stage all unstaged transactions for `account`. Returns the number newly staged.
    pub fn stage_donor(&mut self, account: &str) -> usize {
        let mut added = 0;
        for tx_id in self.donor_tx_ids(account) {
            if self.staged.insert(tx_id) {
                added += 1;
            }
        }
        added
    }

    /// Unstage all staged transactions for `account`. Returns the number unstaged.
    pub fn unstage_donor(&mut self, account: &str) -> usize {
        let mut removed = 0;
        for tx_id in self.donor_tx_ids(account) {
            if self.staged.remove(&tx_id) {
                removed += 1;
            }
        }
        removed
    }

    /// Toggle all transactions for `account`: if any are unstaged, stages all of
    /// them and returns `(true, newly_staged)`; otherwise unstages all and returns
    /// `(false, unstaged)`.
    pub fn toggle_donor(&mut self, account: &str) -> (bool, usize) {
        if self.is_donor_fully_staged(account) {
            (false, self.unstage_donor(account))
        } else {
            (true, self.stage_donor(account))
        }
    }

    /// Stage every unstaged transaction across all donors. Returns the number
    /// newly staged.
    pub fn stage_all(&mut self) -> usize {
        let mut added = 0;
        for tx in &self.transactions {
            if self.staged.insert(tx.id) {
                added += 1;
            }
        }
        added
    }

    /// Preview the transaction text with `#acknowledged` added to its header.
    pub fn preview_acknowledged(&self, tx_id: usize) -> Option<String> {
        let tx = self.transactions.get(tx_id)?;
        Some(add_tag_to_transaction(&tx.raw_text, ACKNOWLEDGED_TAG))
    }

    /// Compute and syntax-validate all file modifications for staged transactions.
    pub fn plan_modifications(&self) -> Result<Vec<FileModification>> {
        let mut batch = EditBatch::new();
        let mut tx_ids: Vec<usize> = self.staged.iter().copied().collect();
        tx_ids.sort_unstable();

        for tx_id in tx_ids {
            let tx = &self.transactions[tx_id];
            let replacement = add_tag_to_transaction(&tx.raw_text, ACKNOWLEDGED_TAG);
            batch.replace_directive(&tx.location, replacement, &self.file_sources)?;
        }

        batch.build_modifications(&self.file_sources)
    }

    /// Write all staged `#acknowledged` tags to their respective source files
    /// after syntax-validating every modified file.
    pub fn apply_staged(&self) -> Result<ApplySummary> {
        if self.staged.is_empty() {
            return Ok(ApplySummary {
                acknowledged_count: 0,
                modified_files: Vec::new(),
            });
        }

        let modifications = self.plan_modifications()?;
        let modified_files = write_modifications(&modifications)?;

        Ok(ApplySummary {
            acknowledged_count: self.staged.len(),
            modified_files,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn get_test_data_path(filename: &str) -> PathBuf {
        // Safely anchors path to the project root directory
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push("tests");
        path.push("data");
        path.push(filename);
        path
    }

    #[test]
    fn test_from_beancount_removes_empty_acknowledgements() {
        let test_cases = ["standalone.beancount", "split.beancount"];
        for filename in test_cases {
            let path = get_test_data_path(filename);
            let got = Acknowledgements::from_beancount(path);
            for (_, acknowledgement) in got
                .expect("expected to load test data successfully")
                .acknowledgements
            {
                // All empty acknowledgements should be removed.
                assert_ne!(acknowledgement.donations.len(), 0);
            }
        }
    }

    #[test]
    fn test_from_beancount_has_expected_number_of_unacknowledged_donations() {
        let mut expected = HashMap::new();
        expected.insert("Income:Donor:PérezJuan", 3);
        expected.insert("Income:Donor:SmithJane", 2);
        expected.insert("Income:Donor:KowalskiJan", 1);
        let test_cases = ["standalone.beancount", "split.beancount"];

        for filename in test_cases {
            let path = get_test_data_path(filename);
            let got = Acknowledgements::from_beancount(path);
            let acknowledgements = got
                .expect("expected to load test data successfully")
                .acknowledgements;
            assert_eq!(expected.len(), acknowledgements.len());
            for (key, count) in &expected {
                assert_eq!(*count, acknowledgements[*key].donations.len());
            }
        }
    }

    #[test]
    fn test_from_beancount_prefers_donation_date_metadata_and_falls_back_to_tx_date() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("donation-date.beancount");
        fs::write(
            &path,
            "\
2026-01-01 open Assets:OperatingFund:Checking USD
2026-01-01 open Income:Donor:LiangJulie USD
  name: \"Julie Liang\"

; Posted on Oct 30, but donation-date is Oct 23.
2026-10-30 * \"check # ***2325\"
  deposit-date: 2026-10-30
  donation-date: 2026-10-23
  bank-description: \"mobile deposit\"
  Income:Donor:LiangJulie -20 USD
  Assets:OperatingFund:Checking 20 USD

; No donation-date metadata; should use transaction date (Oct 28).
2026-10-28 * \"Venmo donation\"
  Income:Donor:LiangJulie -30 USD
  Assets:OperatingFund:Checking 30 USD
",
        )
        .expect("should write temp beancount file");

        let acks =
            Acknowledgements::from_beancount(path).expect("should load temp beancount file");

        let julie = &acks.acknowledgements["Income:Donor:LiangJulie"];
        assert_eq!(julie.donations.len(), 2);
        // Sorted by effective donation date: Oct 23 first, then Oct 28.
        assert_eq!(julie.donations[0].date.to_string(), "2026-10-23");
        assert_eq!(julie.donations[1].date.to_string(), "2026-10-28");

        let rendered = email::render_email(julie);
        assert!(rendered.contains("October 23, 2026 donation of $20"));
        assert!(rendered.contains("October 28, 2026 donation of $30"));
        assert!(!rendered.contains("October 30, 2026"));
    }

    #[test]
    fn test_from_beancount_formats_email_without_quotes() {
        let path = get_test_data_path("standalone.beancount");
        let acks = Acknowledgements::from_beancount(path)
            .expect("expected to load standalone.beancount successfully");
        let jan = &acks.acknowledgements["Income:Donor:KowalskiJan"];
        assert_eq!(
            jan.email.as_deref(),
            Some("Jan Kowalski <jan.kowalski@example.com>")
        );
    }

    #[test]
    fn test_format_email_address_quotes_rfc5322_specials() {
        assert_eq!(
            format_email_address("Jane Smith", "jane@example.com"),
            "Jane Smith <jane@example.com>"
        );
        assert_eq!(
            format_email_address("Smith, Jane", "jane@example.com"),
            "\"Smith, Jane\" <jane@example.com>"
        );
        assert_eq!(
            format_email_address("Dr. Jane Smith", "jane@example.com"),
            "\"Dr. Jane Smith\" <jane@example.com>"
        );
        assert_eq!(
            format_email_address("Jane \"J\" Smith", "jane@example.com"),
            "\"Jane \\\"J\\\" Smith\" <jane@example.com>"
        );
        assert_eq!(
            format_email_address("Jane \\ Smith", "jane@example.com"),
            "\"Jane \\\\ Smith\" <jane@example.com>"
        );
        assert_eq!(
            format_email_address("Income:Donor:SmithJane", "jane@example.com"),
            "\"Income:Donor:SmithJane\" <jane@example.com>"
        );
    }

    #[test]
    fn test_stage_and_apply_across_included_files_and_reload() {
        let dir = tempdir().unwrap();
        for name in [
            "split.beancount",
            "split-accounts.beancount",
            "split-transactions-1.beancount",
            "split-transactions-2.beancount",
        ] {
            fs::copy(get_test_data_path(name), dir.path().join(name)).unwrap();
        }

        let root = dir.path().join("split.beancount");
        let mut ws = Acknowledgements::from_beancount(root).unwrap();
        assert_eq!(ws.total_transaction_count(), 6);
        assert_eq!(ws.staged_count(), 0);

        // Stage all 3 of Juan Pérez's donations (spanning both transaction files).
        let added = ws.stage_donor("Income:Donor:PérezJuan");
        assert_eq!(added, 3);
        assert!(ws.is_donor_fully_staged("Income:Donor:PérezJuan"));
        assert_eq!(ws.staged_count(), 3);

        // Also stage 1 of Jane Smith's 2 donations (in split-transactions-1.beancount).
        let jane_txs = ws.donor_tx_ids("Income:Donor:SmithJane");
        assert_eq!(jane_txs.len(), 2);
        assert!(ws.stage_transaction(jane_txs[0]).unwrap());
        assert!(!ws.is_donor_fully_staged("Income:Donor:SmithJane"));
        assert_eq!(ws.donor_staged_count("Income:Donor:SmithJane"), 1);

        let summary = ws.apply_staged().unwrap();
        assert_eq!(summary.acknowledged_count, 4);
        assert_eq!(summary.modified_files.len(), 2);

        let tx1 = fs::read_to_string(dir.path().join("split-transactions-1.beancount")).unwrap();
        assert!(tx1.contains("2026-10-13 * \"check # 2343\" #acknowledged"));
        assert!(tx1.contains("2026-10-13 * \"Venmo account @example\" #acknowledged"));

        let tx2 = fs::read_to_string(dir.path().join("split-transactions-2.beancount")).unwrap();
        assert!(tx2.contains("2026-10-20 * \"Meeting\" \"check # 2344\" #acknowledged"));
        assert!(tx2.contains("2026-10-27 * \"Meeting\" \"check # 2345\" #acknowledged"));
        // Unstaged transactions remain untouched.
        assert!(tx2.contains("2026-10-26 * \"check # ***9876\"\n"));
        assert!(tx2.contains("2026-10-31 * \"Meeting\" \"check # 1234\"\n")
            || tx2.ends_with("Income:Donor:KowalskiJan -124.00 USD"));
        assert!(!tx2.contains("check # 1234\" #acknowledged"));

        // Reload reflects only the 2 remaining unacknowledged transactions.
        ws.reload().unwrap();
        assert_eq!(ws.staged_count(), 0);
        assert_eq!(ws.total_transaction_count(), 2);
        assert!(!ws.acknowledgements.contains_key("Income:Donor:PérezJuan"));
        assert_eq!(
            ws.acknowledgements["Income:Donor:SmithJane"].donations.len(),
            1
        );
        assert_eq!(
            ws.acknowledgements["Income:Donor:KowalskiJan"].donations.len(),
            1
        );
    }

    #[test]
    fn test_apply_staged_preserves_crlf_comments_and_elided_amounts() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("crlf.beancount");
        let original = concat!(
            "2026-01-01 open Assets:OperatingFund:Checking USD\r\n",
            "2026-01-01 open Income:Donor:LiangJulie USD\r\n",
            "  name: \"Julie Liang\"\r\n",
            "\r\n",
            "2026-10-23 * \"check # ***2325\" #cleared ; donor note\r\n",
            "  Assets:OperatingFund:Checking 20 USD\r\n",
            "  Income:Donor:LiangJulie\r\n",
        );
        fs::write(&file, original).unwrap();

        let mut ws = Acknowledgements::from_beancount(file.clone()).unwrap();
        assert_eq!(ws.total_transaction_count(), 1);
        assert_eq!(ws.stage_all(), 1);
        ws.apply_staged().unwrap();

        let updated = fs::read_to_string(&file).unwrap();
        let expected = concat!(
            "2026-01-01 open Assets:OperatingFund:Checking USD\r\n",
            "2026-01-01 open Income:Donor:LiangJulie USD\r\n",
            "  name: \"Julie Liang\"\r\n",
            "\r\n",
            "2026-10-23 * \"check # ***2325\" #cleared #acknowledged ; donor note\r\n",
            "  Assets:OperatingFund:Checking 20 USD\r\n",
            "  Income:Donor:LiangJulie\r\n",
        );
        assert_eq!(updated, expected);

        ws.reload().unwrap();
        assert_eq!(ws.total_transaction_count(), 0);
    }

    #[test]
    fn test_multi_posting_same_transaction_deduplicates_edits() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("multi.beancount");
        fs::write(
            &file,
            "\
2026-01-01 open Assets:OperatingFund:Checking USD
2026-01-01 open Income:Donor:Alice USD
  name: \"Alice\"
2026-01-01 open Income:Donor:Bob USD
  name: \"Bob\"

2026-10-23 * \"Joint check\"
  Assets:OperatingFund:Checking 100 USD
  Income:Donor:Alice -40 USD
  Income:Donor:Alice -10 USD
  Income:Donor:Bob -50 USD
",
        )
        .unwrap();

        let mut ws = Acknowledgements::from_beancount(file.clone()).unwrap();
        assert_eq!(ws.total_transaction_count(), 1);
        assert_eq!(ws.acknowledgements["Income:Donor:Alice"].donations.len(), 2);
        assert_eq!(ws.donor_tx_ids("Income:Donor:Alice"), vec![0]);
        assert_eq!(ws.donor_tx_ids("Income:Donor:Bob"), vec![0]);

        assert_eq!(ws.stage_donor("Income:Donor:Alice"), 1);
        assert!(ws.is_donor_fully_staged("Income:Donor:Bob"));

        let summary = ws.apply_staged().unwrap();
        assert_eq!(summary.acknowledged_count, 1);
        let updated = fs::read_to_string(&file).unwrap();
        assert!(updated.contains("2026-10-23 * \"Joint check\" #acknowledged\n"));
        assert!(!updated.contains("#acknowledged #acknowledged"));
    }
}
