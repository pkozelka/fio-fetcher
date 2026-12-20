//! Fio by-id uses a statement number, not necessarily the calendar month.
use super::bank::{Request, Source, today};
use super::*;
use chrono::{Datelike, Months};
use regex::Regex;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, HashSet},
    io::Seek,
    process::{Command, Stdio},
};

#[derive(clap::Args)]
pub struct Statements {
    #[command(flatten)]
    local: Local,
    #[command(flatten)]
    source: Source,
    /// Private account-specific list of issued statements and documented gaps.
    #[arg(long)]
    catalog: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    account: String,
    months: Vec<Entry>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    month: String,
    number: Option<u32>,
    unavailable: Option<Confirmation>,
}

// A transport status or free-form error string is never evidence of absence.
#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    issuer_reference: String,
    confirmed_on: Date,
}

fn eligible(day: Date) -> Date {
    day.with_day(1).unwrap() - Months::new(if day.day() >= 3 { 1 } else { 2 })
}

fn candidate(
    db: &mut Connection,
    account: &str,
    catalog: Catalog,
    day: Date,
) -> Result<Option<(Date, u32)>> {
    ensure!(
        catalog.account == account,
        "Wrong statement catalog account"
    );
    let tx = db.transaction()?;
    tx.execute_batch("
 CREATE TABLE IF NOT EXISTS statements(month TEXT PRIMARY KEY,number INTEGER NOT NULL,original BLOB NOT NULL,archived_day TEXT NOT NULL);
 CREATE UNIQUE INDEX IF NOT EXISTS statement_number ON statements(substr(month,1,4),number);
 CREATE TABLE IF NOT EXISTS statement_unavailable(month TEXT PRIMARY KEY,evidence TEXT NOT NULL,recorded_day TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS statement_attempts(day TEXT PRIMARY KEY,month TEXT NOT NULL,number INTEGER NOT NULL,outcome TEXT NOT NULL);")?;
    let mut ids = HashSet::new();
    let mut months = BTreeMap::new();
    for entry in catalog.months {
        let month: Date = format!("{}-01", entry.month).parse()?;
        ensure!(
            month.year() >= 1990 && entry.month == month.format("%Y-%m").to_string(),
            "Invalid month"
        );
        ensure!(months.insert(month, entry).is_none(), "Duplicate month");
    }
    let mut next = None;
    for (month, entry) in months.into_iter().rev() {
        if month > eligible(day) {
            continue;
        }
        let archived: Option<u32> = tx.query_row(
            "SELECT max(number) FROM statements WHERE month=?",
            [month],
            |r| r.get(0),
        )?;
        match (entry.number, entry.unavailable) {
            (Some(id), None) if id > 0 => {
                ensure!(
                    ids.insert((month.year(), id)),
                    "Duplicate annual statement number"
                );
                let conflict: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM statements
                        WHERE substr(month,1,4)=? AND number=? AND month<>?)",
                    params![month.year().to_string(), id, month],
                    |r| r.get(0),
                )?;
                ensure!(
                    !conflict,
                    "Statement number already archived for another month"
                );
                tx.execute("DELETE FROM statement_unavailable WHERE month=?", [month])?;
                ensure!(
                    archived.is_none_or(|number| number == id),
                    "Catalog changed an archived statement number"
                );
                if archived.is_none() && next.is_none() {
                    next = Some((month, id))
                }
            }
            (None, Some(evidence)) => {
                ensure!(
                    !evidence.issuer_reference.trim().is_empty()
                        && evidence.confirmed_on >= month + Months::new(1)
                        && evidence.confirmed_on <= day,
                    "Expected dated issuer confirmation after the statement month"
                );
                ensure!(archived.is_none(), "Catalog contradicts archived statement");
                tx.execute(
                    "INSERT OR IGNORE INTO statement_unavailable VALUES(?,?,?)",
                    params![month, serde_json::to_string(&evidence)?, day],
                )?;
            }
            _ => anyhow::bail!("Expected issued number or documented absence"),
        }
    }
    let attempted: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM statement_attempts WHERE day=?)",
        [day],
        |r| r.get(0),
    )?;
    tx.commit()?;
    Ok(if attempted { None } else { next })
}

fn validate(raw: &[u8], account: &str, month: Date, dir: &Path) -> Result<()> {
    ensure!(
        raw.starts_with(b"%PDF-") && raw.trim_ascii_end().ends_with(b"%%EOF"),
        "Malformed PDF"
    );
    // Parse the actual document, reject parser repairs and never expose its diagnostics.
    let mut input = tempfile::tempfile_in(dir)?;
    input.write_all(raw)?;
    input.rewind()?;
    let output = Command::new("/usr/bin/pdftotext")
        .env_clear()
        .args(["-layout", "-enc", "UTF-8", "-", "-"])
        .stdin(Stdio::from(input))
        .output()
        .context("Poppler pdftotext required")?;
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "Malformed PDF"
    );
    let text = std::str::from_utf8(&output.stdout)?;
    let header = text.split('\u{c}').next().unwrap_or_default();
    let account_re = Regex::new(
        r"(?im)^\s*(?:číslo účtu|účet|account(?: number)?)\s*:?\s*([0-9]{1,10})\s*/\s*2010\b",
    )?;
    let period_re = Regex::new(
        r"(?im)^\s*(?:období|výpis za období|za období|(?:statement )?period)\s*:?\s*(?:od\s+)?([0-9]{1,2}\.\s*[0-9]{1,2}\.\s*[0-9]{4}|[0-9]{4}-[0-9]{2}-[0-9]{2})\s*(?:-|–|—|až|do|to)\s*([0-9]{1,2}\.\s*[0-9]{1,2}\.\s*[0-9]{4}|[0-9]{4}-[0-9]{2}-[0-9]{2})\b",
    )?;
    let accounts: Vec<_> = account_re.captures_iter(header).collect();
    let dates: Vec<_> = period_re.captures_iter(header).collect();
    ensure!(
        accounts.len() == 1
            && accounts[0][1].trim_start_matches('0') == account.trim_start_matches('0'),
        "Unverified PDF account"
    );
    let parse = |s: &str| {
        Date::parse_from_str(&s.split_whitespace().collect::<String>(), "%d.%m.%Y")
            .or_else(|_| s.parse())
    };
    ensure!(
        dates.len() == 1
            && parse(&dates[0][1])? == month
            && parse(&dates[0][2])? == (month + Months::new(1)).pred_opt().unwrap(),
        "Unverified PDF period"
    );
    Ok(())
}

impl Statements {
    pub fn run(self) -> Result<()> {
        let meta = self.catalog.symlink_metadata()?;
        ensure!(
            meta.is_file() && private(&meta) && meta.len() < 1024 * 1024,
            "Expected private statement catalog"
        );
        let catalog: Catalog = serde_json::from_slice(&fs::read(self.catalog)?)
            .map_err(|_| anyhow::anyhow!("Invalid statement catalog"))?;
        let mut archive = self.local.open(true)?;
        let db = &mut archive.db;
        let day = today()?;
        let Some((month, id)) = candidate(db, &self.local.account, catalog, day)? else {
            println!("{}", json!({"attempted":false}));
            return Ok(());
        };
        let raw = self
            .source
            .fetch(db, Request::Statement(month.year(), id), || {
                ensure!(today()? == day, "Prague date changed; replan on next run");
                db.execute(
                    "INSERT INTO statement_attempts VALUES(?,?,?,'pending')",
                    params![day, month, id],
                )?;
                Ok(())
            });
        let outcome = |status: &str| {
            db.execute(
                "UPDATE statement_attempts SET outcome=? WHERE day=?",
                params![status, day],
            )
        };
        let raw = match raw {
            Ok(bytes) => bytes,
            Err(e) => {
                outcome(
                    e.downcast_ref::<super::bank::BankError>()
                        .map_or("transient", |e| e.kind()),
                )?;
                return Err(e);
            }
        };
        if let Err(e) = validate(&raw, &self.local.account, month, &self.local.data_dir) {
            outcome(if e.to_string() == "Malformed PDF" {
                "malformed"
            } else {
                "unverified"
            })?;
            return Err(e);
        }
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO statements VALUES(?,?,?,?)",
            params![month, id, raw, day],
        )?;
        tx.execute(
            "UPDATE statement_attempts SET outcome='archived' WHERE day=?",
            [day],
        )?;
        tx.commit()?;
        println!("{}", json!({"attempted":true,"archived":month}));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prague_cutoff() {
        let date = |s: &str| s.parse::<Date>().unwrap();
        assert_eq!(eligible(date("2027-01-02")), date("2026-11-01"));
        assert_eq!(eligible(date("2027-01-03")), date("2026-12-01"));
        for (iso, expected) in [
            ("2026-07-02T21:59:59Z", "2026-05-01"),
            ("2026-07-02T22:00:00Z", "2026-06-01"),
            ("2027-01-02T23:00:00Z", "2026-12-01"),
        ] {
            let ms = chrono::DateTime::parse_from_rfc3339(iso)
                .unwrap()
                .timestamp_millis();
            assert_eq!(
                eligible(crate::client::api::prague_date(ms).unwrap()),
                date(expected)
            );
        }
    }
}
