use rustledger_core::{MetaValue, NaiveDate, Open, directive::Directive, position::Position};
use rustledger_loader::{LoadResult, Loader};
use rustledger_query::parse;
use rustledger_query::{Value, executor::Executor};
use std::{collections::HashMap, path::PathBuf};

pub mod email;

pub struct Acknowledgement {
    pub name: String,
    pub email: Option<String>,
    pub donations: Vec<Donation>,
}

pub struct Donation {
    pub date: NaiveDate,
    pub amount: Box<Position>,
    pub narration: String,
}

pub struct Acknowledgements {
    pub acknowledgements: HashMap<String, Acknowledgement>,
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

fn extract_donors(result: &LoadResult) -> HashMap<String, Acknowledgement> {
    let mut donors = HashMap::new();
    for directive in &result.directives {
        if let Directive::Open(open) = &directive.value {
            if open.account.starts_with("Income:Donor:") {
                let account = open.account.to_string();
                donors.entry(account).or_insert_with(|| {
                    let name = extract_name(&open);
                    let email = extract_email(&name, &open);
                    Acknowledgement {
                        name,
                        email,
                        donations: vec![],
                    }
                });
            }
        }
    }
    donors
}

fn extract_unacknowledged_donations(
    result: &LoadResult,
) -> anyhow::Result<Vec<(String, Donation)>> {
    let mut donations = Vec::new();
    let mut executor = Executor::new_with_sources(&result.directives, &result.source_map);
    let query = parse(
        "
            SELECT account, COALESCE(ENTRY_META('donation-date'), date), narration, position
            WHERE 'acknowledged' NOT IN tags
            AND account ~ '^Income:Donor:'
            ORDER BY account ASC, COALESCE(ENTRY_META('donation-date'), date) ASC
            ",
    )?;
    let mut query_result = executor.execute(&query)?;
    for row in query_result.rows.iter_mut() {
        let position = row.pop();
        let narration = row.pop();
        let date = row.pop();
        let account = row.pop();

        let parsed_date = match &date {
            Some(Value::Date(d)) => Some(*d),
            Some(Value::String(s)) => s.parse::<NaiveDate>().ok(),
            _ => None,
        };

        if let Some(Value::String(account)) = &account
            && let Some(Value::String(narration)) = &narration
            && let Some(date) = parsed_date
            && let Some(Value::Position(position)) = &position
        {
            donations.push((
                account.clone(),
                Donation {
                    date,
                    amount: position.clone(),
                    narration: narration.clone(),
                },
            ));
        } else {
            return Err(anyhow::anyhow!(
                "Invalid account {:?}, date {:?}, narration {:?}, or position {:?}",
                account,
                date,
                narration,
                position
            ));
        }
    }
    Ok(donations)
}

impl Acknowledgements {
    pub fn from_beancount(path: PathBuf) -> anyhow::Result<Self> {
        let result = Loader::new().load(&path)?;
        let mut acknowledgements = extract_donors(&result);
        let donations = extract_unacknowledged_donations(&result)?;
        for (account, donation) in donations {
            match acknowledgements.get_mut(&account) {
                Some(acknowledgement) => {
                    acknowledgement.donations.push(donation);
                }
                None => {
                    return Err(anyhow::anyhow!("Missing metadata for account {}", account));
                }
            }
        }
        // Delete all entries with no donations.
        acknowledgements.retain(|_, value| value.donations.len() != 0);
        Ok(Acknowledgements { acknowledgements })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut path = std::env::temp_dir();
        path.push(format!(
            "adzuki-acknowledge-donation-date-{}.beancount",
            std::process::id()
        ));
        std::fs::write(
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

        let acks = Acknowledgements::from_beancount(path.clone())
            .expect("should load temp beancount file");
        let _ = std::fs::remove_file(&path);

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
}
