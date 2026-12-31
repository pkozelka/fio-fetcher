//! Domestic payment preparation is independent of scheduled archive operations.
mod submit;
use super::*;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::io::IsTerminal;

#[derive(clap::Args)]
pub struct Payments {
    #[command(flatten)]
    location: Location,
    /// Private JSON for automation or batches. Omit for a single payment prompt.
    #[arg(long)]
    input: Option<PathBuf>,
    /// Write a new private XML file for local review. Never overwrites.
    #[arg(long)]
    export_xml: Option<PathBuf>,
    /// Upload for separate signature in Fio. Never authorizes a transfer.
    #[arg(long, requires_all=["payment_token_file","profile"], conflicts_with="export_xml")]
    submit: bool,
    /// Dedicated owner-only payment credential. Never defaults to a sync token.
    #[arg(long, requires = "submit")]
    payment_token_file: Option<PathBuf>,
    /// Required with --submit --input. Exact XML SHA-256 from the preview.
    #[arg(long,requires_all=["submit","input"])]
    confirm_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    account_from: String,
    orders: Orders,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Orders {
    One(Box<Order>),
    Many(Vec<Order>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Order {
    account_to: String,
    bank_code: String,
    currency: String,
    amount: String,
    date: String,
    ks: Option<String>,
    vs: Option<String>,
    ss: Option<String>,
    message: Option<String>,
    comment: Option<String>,
}

struct Batch {
    xml: String,
    ids: BTreeSet<String>,
    total: u128,
    source: Value,
}

fn sha(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn digits(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn account_part(s: &str, width: usize) -> Result<&str> {
    ensure!(
        digits(s, width) && !s.trim_start_matches('0').is_empty(),
        "Invalid account number"
    );
    let sum: u32 = s
        .bytes()
        .rev()
        .enumerate()
        .map(|(i, b)| u32::from(b - b'0') << i)
        .sum();
    ensure!(sum.is_multiple_of(11), "Invalid account checksum");
    Ok(s.trim_start_matches('0'))
}

fn recipient(s: &str) -> Result<String> {
    Ok(if let Some((prefix, base)) = s.split_once('-') {
        format!("{}-{}", account_part(prefix, 6)?, account_part(base, 10)?)
    } else {
        account_part(s, 10)?.to_owned()
    })
}

fn cents(s: &str) -> Result<u64> {
    let (a, b) = s.split_once('.').unwrap_or((s, "00"));
    ensure!(
        digits(a, 16) && digits(b, 2),
        "Expected decimal amount with at most two fractional digits"
    );
    let value = a.parse::<u64>()? * 100 + b.parse::<u64>()? * if b.len() == 1 { 10 } else { 1 };
    ensure!(value > 0, "Amount must be positive");
    Ok(value)
}
fn money(value: u128) -> String {
    format!("{}.{:02}", value / 100, value % 100)
}

fn field(xml: &mut String, name: &str, value: &str) {
    let text = value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    xml.push_str(&format!("<{name}>{text}</{name}>"));
}

impl Order {
    fn render(self, from: &str, today: Date) -> Result<(String, u64)> {
        let to = recipient(&self.account_to)?;
        ensure!(
            digits(&self.bank_code, 4) && self.bank_code.len() == 4 && self.bank_code != "0000",
            "Invalid bank code"
        );
        ensure!(
            self.currency == "CZK",
            "Only domestic CZK orders are supported"
        );
        let amount = cents(&self.amount)?;
        let date = self.date.parse::<Date>().context("Invalid payment date")?;
        ensure!(
            date >= today && self.date.len() == 10 && date.to_string() == self.date,
            "Expected a current or future Prague date (YYYY-MM-DD)"
        );
        let mut xml = String::from("<DomesticTransaction>");
        field(&mut xml, "accountFrom", from);
        field(&mut xml, "currency", "CZK");
        field(&mut xml, "amount", &money(amount.into()));
        field(&mut xml, "accountTo", &to);
        field(&mut xml, "bankCode", &self.bank_code);
        for (name, value, max) in [("ks", self.ks, 4), ("vs", self.vs, 10), ("ss", self.ss, 10)] {
            if let Some(v) = value {
                ensure!(digits(&v, max), "Invalid {name} symbol");
                field(&mut xml, name, &v);
            }
        }
        field(&mut xml, "date", &self.date);
        for (name, value) in [
            ("messageForRecipient", self.message),
            ("comment", self.comment),
        ] {
            if let Some(v) = value {
                ensure!(
                    !v.trim().is_empty()
                        && v.chars().count() <= 140
                        && !v
                            .chars()
                            .any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}')),
                    "Invalid {name} text"
                );
                field(&mut xml, name, &v);
            }
        }
        field(&mut xml, "paymentType", "431001");
        xml.push_str("</DomesticTransaction>");
        Ok((xml, amount))
    }
}

fn prepare(input: Input, account: &str, today: Date) -> Result<Batch> {
    let from = account_part(&input.account_from, 10)?;
    ensure!(
        from == account_part(account, 10)?,
        "Source does not match selected account"
    );
    let orders = match input.orders {
        Orders::One(order) => vec![*order],
        Orders::Many(v) => v,
    };
    ensure!(!orders.is_empty(), "Empty payment batch");
    let mut batch = Batch {
        xml: String::from(r#"<?xml version="1.0" encoding="UTF-8"?><Import><Orders>"#),
        ids: BTreeSet::new(),
        total: 0,
        source: serde_json::json!({"kind":"interactive"}),
    };
    for (i, order) in orders.into_iter().enumerate() {
        let (body, amount) = order
            .render(from, today)
            .with_context(|| format!("Order {}", i + 1))?;
        ensure!(
            batch.ids.insert(sha(body.as_bytes())),
            "Duplicate payment in batch"
        );
        batch.total += u128::from(amount);
        batch.xml.push_str(&body);
        ensure!(
            batch.xml.len() + 18 <= 2_000_000,
            "Fio XML exceeds size limit"
        );
    }
    batch.xml.push_str("</Orders></Import>");
    Ok(batch)
}

fn read_private(path: &Path, limit: u64) -> Result<Vec<u8>> {
    reject_symlink_components(path)?;
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1 && private(&m),
        "Use a private regular file (chmod 600)"
    );
    let raw = bank::read_limited(&f, limit)?;
    let now = f.metadata()?;
    ensure!(
        m.modified()? == now.modified()? && m.len() == raw.len() as u64 && m.len() == now.len(),
        "Input changed while reading"
    );
    Ok(raw)
}

fn prompt(label: &str) -> Result<String> {
    eprint!("{label}: ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    ensure!(
        std::io::stdin().read_line(&mut line)? > 0,
        "Payment input cancelled"
    );
    Ok(line.trim().to_owned())
}
fn optional(label: &str) -> Result<Option<String>> {
    let value = prompt(label)?;
    Ok((!value.is_empty()).then_some(value))
}

fn single(from: &str, today: Date) -> Result<Input> {
    account_part(from, 10)?;
    if std::io::stderr().is_terminal() {
        eprintln!("Domestic CZK payment from {from}/2010");
    }
    let recipient = prompt("Recipient account (prefix-number/bank or number/bank)")?;
    let (to, bank) = recipient.split_once('/').context("Expected account/bank")?;
    let order = Order {
        account_to: to.to_owned(),
        bank_code: bank.to_owned(),
        currency: "CZK".into(),
        amount: prompt("Amount in CZK")?.replace(',', "."),
        date: optional(&format!("Due date YYYY-MM-DD [{today}]"))?
            .unwrap_or_else(|| today.to_string()),
        vs: optional("VS [optional]")?,
        message: optional("Message for recipient [optional]")?,
        ks: None,
        ss: None,
        comment: None,
    };
    Ok(Input {
        account_from: from.to_owned(),
        orders: Orders::One(Box::new(order)),
    })
}

impl Payments {
    pub fn run(self) -> Result<()> {
        let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        ensure!(
            !self.submit || self.input.is_some() || terminal,
            "Interactive submission requires a terminal"
        );
        let resolved = self.location.resolve()?;
        let from = &resolved.local.account;
        let today = bank::today()?;
        let mut summary = serde_json::json!({"status":"preview","currency":"CZK"});
        let input = if let Some(path) = &self.input {
            let raw = read_private(path, 2_000_000)?;
            summary["input_sha256"] = sha(&raw).into();
            summary["input_md5"] = format!("{:x}", md5::compute(&raw)).into();
            summary["input_bytes"] = raw.len().into();
            serde_json::from_slice(&raw)
                .map_err(|_| anyhow::anyhow!("Invalid payment JSON or unknown fields"))?
        } else {
            single(from, today)?
        };
        let mut batch = prepare(input, from, today)?;
        if let Some(path) = &self.input {
            batch.source = serde_json::json!({"kind":"json","path":std::path::absolute(path)?,
                "sha256":summary["input_sha256"],"md5":summary["input_md5"],"bytes":summary["input_bytes"]});
        }
        let xml = batch.xml.as_bytes();
        let digest = sha(xml);
        if self.input.is_none() && terminal {
            let doc = roxmltree::Document::parse(&batch.xml)?;
            let get = |tag: &str| {
                doc.descendants()
                    .find(|n| n.has_tag_name(tag))
                    .and_then(|n| n.text())
                    .unwrap_or("-")
            };
            eprintln!(
                "Review: {} CZK to {}/{} on {} | VS {} | {}",
                get("amount"),
                get("accountTo"),
                get("bankCode"),
                get("date"),
                get("vs"),
                get("messageForRecipient")
            );
        }
        if let Some(path) = &self.export_xml {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            f.write_all(xml)?;
            f.sync_all()?;
        }
        summary["observed_utc"] = chrono::Utc::now().to_rfc3339().into();
        summary["count"] = batch.ids.len().into();
        summary["total_czk"] = money(batch.total).into();
        summary["xml_sha256"] = digest.clone().into();
        summary["xml_md5"] = format!("{:x}", md5::compute(xml)).into();
        summary["xml_bytes"] = xml.len().into();
        if self.submit {
            if self.input.is_some() {
                ensure!(
                    self.confirm_sha256.as_deref() == Some(&digest),
                    "Review the batch and confirm the exact XML SHA-256"
                );
            } else {
                ensure!(
                    prompt("Type SUBMIT to send for signature in Fio, anything else cancels")?
                        == "SUBMIT",
                    "Cancelled; nothing uploaded"
                );
            }
            return submit::submit(
                &resolved.local,
                resolved.token_file.as_deref(),
                self.payment_token_file
                    .as_deref()
                    .context("Missing payment credential")?,
                &batch,
                today,
                &mut summary,
            );
        }
        println!("{summary}");
        Ok(())
    }
}
