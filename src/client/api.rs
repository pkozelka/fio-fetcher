//! FIO Banka REST API client implementation.

use anyhow::{Context, Result};
use chrono::NaiveDate;
use log::{info, warn};
use serde::Deserialize;
use std::time::Instant;

use super::{AccountInfo, FioClient, Transaction};

const BASE_URL: &str = "https://fioapi.fio.cz/v1/rest";

/// FIO Banka API client using reqwest blocking HTTP client.
///
/// Handles JSON deserialization of FIO's column-based format
/// and enforces minimum 30-second spacing between API calls per token.
pub struct FioApiClient {
    token: String,
    client: reqwest::blocking::Client,
    last_request: std::sync::Mutex<Option<Instant>>,
}

impl FioApiClient {
    pub fn new(token: &str) -> Self {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .expect("Failed to create HTTP client");
        Self {
            token: token.to_string(),
            client,
            last_request: std::sync::Mutex::new(None),
        }
    }

    /// Ensure at least 30 seconds have passed since the last API request.
    /// FIO enforces a rate limit of 1 request per 30 seconds per token.
    fn rate_limit(&self) {
        let mut guard = self.last_request.lock().unwrap();
        if let Some(last) = *guard {
            let elapsed = last.elapsed();
            if elapsed < std::time::Duration::from_secs(30) {
                let wait = std::time::Duration::from_secs(30) - elapsed;
                warn!("Rate limit: waiting {:?} before next FIO API call", wait);
                std::thread::sleep(wait);
            }
        }
        *guard = Some(Instant::now());
    }

    /// Fetch the full FIO API response for a date range.
    fn fetch_period(&self, from: &NaiveDate, to: &NaiveDate) -> Result<FioApiResponse> {
        anyhow::ensure!(
            self.token.len() == 64 && self.token.bytes().all(|c| c.is_ascii_alphanumeric()),
            "Invalid Fio API token format"
        );
        anyhow::ensure!(from <= to, "Invalid date range");
        self.rate_limit();
        let url = format!(
            "{}/periods/{}/{}/{}/transactions.json",
            BASE_URL,
            self.token,
            from.format("%Y-%m-%d"),
            to.format("%Y-%m-%d"),
        );
        info!("Fetching transactions from {} to {}", from, to);
        let response = self
            .client
            .get(&url)
            .send()
            .map_err(|e| e.without_url())
            .context("Failed to fetch transactions from Fio API")?;

        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("Fio API returned HTTP {}", status);
        }

        let body = response
            .text()
            .map_err(|e| e.without_url())
            .context("Failed to read Fio API response")?;
        let api_response: FioApiResponse =
            serde_json::from_str(&body).map_err(|_| anyhow::anyhow!("Invalid Fio API response"))?;

        Ok(api_response)
    }
}

impl FioClient for FioApiClient {
    fn get_period(
        &self,
        from: &NaiveDate,
        to: &NaiveDate,
    ) -> Result<(AccountInfo, Vec<Transaction>)> {
        let statement = self.fetch_period(from, to)?.account_statement;
        let mut transactions = Vec::new();
        if let Some(list) = statement.transaction_list {
            let mut ids = std::collections::HashSet::new();
            for raw in list.transaction {
                let t = raw
                    .to_transaction()
                    .context("Malformed transaction; period not stored")?;
                anyhow::ensure!(
                    t.date >= *from && t.date <= *to,
                    "Transaction out of period"
                );
                anyhow::ensure!(ids.insert(t.id), "Duplicate transaction in period");
                transactions.push(t);
            }
        }
        let info = statement.info;
        Ok((
            AccountInfo {
                account_id: info.account_id,
                currency: info.currency,
                iban: info.iban,
                bic: info.bic,
                opening_balance: info.opening_balance,
                closing_balance: info.closing_balance,
            },
            transactions,
        ))
    }
}

// ── FIO API JSON response types ────────────────────────────────────

/// Top-level FIO API response.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FioApiResponse {
    account_statement: FioAccountStatement,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FioAccountStatement {
    info: FioAccountInfo,
    transaction_list: Option<FioTransactionList>,
}

#[derive(Debug, Deserialize)]
struct FioAccountInfo {
    #[serde(rename = "accountId")]
    account_id: String,
    currency: String,
    iban: String,
    bic: String,
    #[serde(rename = "openingBalance")]
    opening_balance: serde_json::Number,
    #[serde(rename = "closingBalance")]
    closing_balance: serde_json::Number,
}

#[derive(Debug, Deserialize)]
struct FioTransactionList {
    transaction: Vec<FioRawTransaction>,
}

#[derive(Debug, Deserialize)]
#[serde(transparent)]
pub(crate) struct FioRawTransaction(pub serde_json::Value);

pub(crate) fn scalar(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub(crate) fn prague_date(ms: i64) -> Option<NaiveDate> {
    let d = jiff::Timestamp::from_millisecond(ms)
        .ok()?
        .in_tz("Europe/Prague")
        .ok()?
        .date();
    NaiveDate::from_ymd_opt(d.year().into(), d.month() as u32, d.day() as u32)
}

pub(crate) fn bank_date(v: &serde_json::Value) -> Option<NaiveDate> {
    if let Some(ms) = v.as_i64() {
        return prague_date(ms);
    }
    let s = v.as_str()?;
    let (date, offset) = s.split_at_checked(10)?;
    if !offset.is_empty() {
        let sign = offset.starts_with(['+', '-']);
        let digits = offset.get(1..)?.replace(':', "");
        if !sign
            || !(offset.len() == 5 || offset.as_bytes().get(3) == Some(&b':') && offset.len() == 6)
            || digits.len() != 4
            || !digits.bytes().all(|b| b.is_ascii_digit())
            || &digits[..2] > "23"
            || &digits[2..] > "59"
        {
            return None;
        }
    }
    date.parse().ok()
}

impl FioRawTransaction {
    pub(crate) fn to_transaction(&self) -> Option<Transaction> {
        let id = self.get_i64("column22")?;
        let date = bank_date(&self.0["column0"]["value"])?;
        let amount = self.get_string("column1")?.parse().ok()?;
        let currency = self
            .get_string("column14")
            .filter(|v| v.len() == 3 && v.bytes().all(|c| c.is_ascii_uppercase()))?;
        if id <= 0 {
            return None;
        }

        Some(Transaction {
            id,
            date,
            amount,
            currency,
            counter_account: self.get_string("column2").unwrap_or_default(),
            counter_account_name: self.get_string("column10").unwrap_or_default(),
            bank_code: self.get_string("column3").unwrap_or_default(),
            vs: self.get_string("column5").unwrap_or_default(),
            ks: self.get_string("column4").unwrap_or_default(),
            ss: self.get_string("column6").unwrap_or_default(),
            user_id: self.get_string("column7").unwrap_or_default(),
            transaction_type: self.get_string("column8").unwrap_or_default(),
            performed: self.get_string("column9").unwrap_or_default(),
            message: self.get_string("column16").unwrap_or_default(),
            comment: self.get_string("column25").unwrap_or_default(),
            instruction_id: self.get_i64("column17").unwrap_or(0),
            bic: self.get_string("column26").unwrap_or_default(),
        })
    }

    fn get_string(&self, key: &str) -> Option<String> {
        scalar(&self.0[key]["value"])
    }
    fn get_i64(&self, key: &str) -> Option<i64> {
        let s = self.get_string(key)?;
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse().ok())?
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_raw_transaction_to_transaction() {
        let raw_json = r#"{
            "column22": {"name": "ID pohybu", "value": 12345678},
            "column0": {"name": "Datum", "value": "2024-01-15+0200"},
            "column1": {"name": "Objem", "value": -1500.0},
            "column14": {"name": "Měna", "value": "CZK"},
            "column2": {"name": "Protiúčet", "value": "123456789"},
            "column3": {"name": "Kód banky", "value": "2010"},
            "column5": {"name": "VS", "value": "0012345678"},
            "column4": {"name": "KS", "value": ""},
            "column6": {"name": "SS", "value": "002"},
            "column7": {"name": "Uživatelská identifikace", "value": ""},
            "column8": {"name": "Typ", "value": "Platba"},
            "column9": {"name": "Provedl", "value": ""},
            "column10": {"name": "Název protiúčtu", "value": "John Doe"},
            "column16": {"name": "Zpráva pro příjemce", "value": "Invoice 123"},
            "column17": {"name": "ID pokynu", "value": 99},
            "column25": {"name": "Komentář", "value": ""},
            "column26": {"name": "BIC", "value": ""}
        }"#;

        let raw: FioRawTransaction = serde_json::from_str(raw_json).unwrap();
        let txn = raw.to_transaction().unwrap();

        assert_eq!(txn.id, 12345678);
        assert_eq!(txn.instruction_id, 99);
        assert_eq!(txn.ss, "002");
        assert_eq!(txn.date, NaiveDate::from_ymd_opt(2024, 1, 15).unwrap());
        assert_eq!(txn.amount.to_string(), "-1500.0");
        assert_eq!(txn.currency, "CZK");
        assert_eq!(txn.counter_account, "123456789");
        assert_eq!(txn.counter_account_name, "John Doe");
        assert_eq!(txn.bank_code, "2010");
        assert_eq!(txn.vs, "0012345678");
        assert_eq!(txn.transaction_type, "Platba");
        assert_eq!(txn.message, "Invoice 123");
    }

    #[test]
    fn test_date_parsing_with_timezone() {
        let raw_json = r#"{
            "column22": {"name": "ID", "value": 1},
            "column0": {"name": "Datum", "value": "2024-06-30+0200"},
            "column1": {"name": "Objem", "value": 100.0},
            "column14": {"name": "Měna", "value": "CZK"}
        }"#;

        let raw: FioRawTransaction = serde_json::from_str(raw_json).unwrap();
        let txn = raw.to_transaction().unwrap();
        assert_eq!(txn.date, NaiveDate::from_ymd_opt(2024, 6, 30).unwrap());
    }

    #[test]
    fn exact_money_and_missing_currency() {
        let mut row:FioRawTransaction=serde_json::from_str(r#"{"column22":{"value":"1"},"column0":{"value":1340661600000},"column1":{"value":-9007199254740993.030},"column2":{"value":"CZK"},"column10":null}"#).unwrap();
        assert!(row.to_transaction().is_none());
        row.0["column14"] = serde_json::json!({"value":"EUR"});
        let t = row.to_transaction().unwrap();
        assert_eq!(t.amount.to_string(), "-9007199254740993.030");
        assert_eq!(t.date.to_string(), "2012-06-26");
    }

    #[test]
    fn test_date_parsing_plain() {
        let raw_json = r#"{
            "column22": {"name": "ID", "value": 1},
            "column0": {"name": "Datum", "value": "2024-01-15"},
            "column1": {"name": "Objem", "value": 100.0},
            "column14": {"name": "Měna", "value": "CZK"}
        }"#;

        let raw: FioRawTransaction = serde_json::from_str(raw_json).unwrap();
        let txn = raw.to_transaction().unwrap();
        assert_eq!(txn.date, NaiveDate::from_ymd_opt(2024, 1, 15).unwrap());
    }
}
