//! Domestic payment preparation is independent of scheduled archive operations.
mod submit;
use super::*;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(clap::Args)]
pub struct Payments {
    #[command(flatten)]
    common: Common,
    /// Recipient account including bank code, e.g. prefix-number/bank.
    #[arg(long)]
    to: String,
    /// CZK amount in decimal notation.
    #[arg(long)]
    amount: String,
    /// Due date YYYY-MM-DD (default today in Prague).
    #[arg(long)]
    date: Option<String>,
    #[arg(long)]
    vs: Option<String>,
    #[arg(long)]
    ks: Option<String>,
    /// Specific symbol (1–10 digits).
    #[arg(long)]
    ss: Option<String>,
    /// Message for the recipient (up to 140 characters).
    #[arg(long)]
    message: Option<String>,
    /// Per-account idempotency key, also prefixed to the sender comment.
    #[arg(long)]
    external_id: Option<String>,
    /// Sender’s own note (up to 140 characters).
    #[arg(long)]
    comment: Option<String>,
}

#[derive(clap::Args)]
pub struct PaymentJson {
    #[command(flatten)]
    common: Common,
    /// Private JSON file, or "-" for stdin (default).
    #[arg(long, default_value = "-")]
    input: PathBuf,
}

#[derive(clap::Args)]
struct Common {
    #[command(flatten)]
    location: Location,
    /// Preview only. Without this flag the command submits for signature in Fio.
    #[arg(long)]
    dry: bool,
    /// Write a new owner-only XML file during preview.
    #[arg(long, requires = "dry")]
    export_xml: Option<PathBuf>,
    /// Override the dedicated token file from payments.toml.
    #[arg(long, requires = "profile")]
    payment_token_file: Option<PathBuf>,
    /// Optional guard against changes since a previous preview.
    #[arg(long, conflicts_with = "dry")]
    confirm_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default, deserialize_with = "source_account")]
    account_from: Option<String>,
    orders: Orders,
}

// Omission selects the profile. Explicit null must not disable a source check.
fn source_account<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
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
    external_id: Option<String>,
    comment: Option<String>,
}

struct Batch {
    xml: String,
    ids: BTreeSet<String>,
    external: BTreeMap<String, String>,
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

fn sender_comment(id: Option<&str>, comment: Option<String>) -> Result<Option<String>> {
    let Some(id) = id else { return Ok(comment) };
    ensure!(
        !id.is_empty() && id.trim() == id && id.chars().count() <= 140,
        "Invalid external ID"
    );
    let Some(note) = comment.filter(|c| !c.trim().is_empty()) else {
        return Ok(Some(id.to_owned()));
    };
    let prefix = format!("{id} :: ");
    ensure!(
        prefix.chars().count() < 140,
        "External ID leaves no space for a comment"
    );
    Ok(Some(prefix.chars().chain(note.chars()).take(140).collect()))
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
            (
                "comment",
                sender_comment(self.external_id.as_deref(), self.comment)?,
            ),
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
    let from = account_part(account, 10)?;
    if let Some(expected) = input.account_from {
        ensure!(
            from == account_part(&expected, 10)?,
            "Source does not match selected account"
        );
    }
    let orders = match input.orders {
        Orders::One(order) => vec![*order],
        Orders::Many(v) => v,
    };
    ensure!(!orders.is_empty(), "Empty payment batch");
    let mut batch = Batch {
        xml: String::from(r#"<?xml version="1.0" encoding="UTF-8"?><Import><Orders>"#),
        ids: BTreeSet::new(),
        external: BTreeMap::new(),
        total: 0,
        source: serde_json::json!({"kind":"cli"}),
    };
    for (i, order) in orders.into_iter().enumerate() {
        let external_id = order.external_id.clone();
        let (body, amount) = order
            .render(from, today)
            .with_context(|| format!("Order {}", i + 1))?;
        let fingerprint = sha(body.as_bytes());
        if let Some(id) = external_id {
            ensure!(
                batch.external.insert(id, fingerprint.clone()).is_none(),
                "Duplicate external ID in batch"
            );
        }
        ensure!(batch.ids.insert(fingerprint), "Duplicate payment in batch");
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

impl Payments {
    pub fn run(self) -> Result<()> {
        let (to, bank) = self.to.split_once('/').context("Expected account/bank")?;
        self.common.run(None, |today| {
            Ok(Input {
                account_from: None,
                orders: Orders::One(Box::new(Order {
                    account_to: to.to_owned(),
                    bank_code: bank.to_owned(),
                    currency: "CZK".into(),
                    amount: self.amount.replace(',', "."),
                    date: self.date.unwrap_or_else(|| today.to_string()),
                    vs: self.vs,
                    ks: self.ks,
                    ss: self.ss,
                    message: self.message,
                    comment: self.comment,
                    external_id: self.external_id,
                })),
            })
        })
    }
}

impl PaymentJson {
    pub fn run(self) -> Result<()> {
        use std::io::IsTerminal;
        let (raw, source) = if self.input == Path::new("-") {
            ensure!(
                !std::io::stdin().is_terminal(),
                "Pipe JSON to stdin or specify --input FILE"
            );
            (
                bank::read_limited(std::io::stdin().lock(), 2_000_000)?,
                serde_json::json!({"kind":"stdin"}),
            )
        } else {
            (
                read_private(&self.input, 2_000_000)?,
                serde_json::json!({"kind":"json","path":std::path::absolute(self.input)?}),
            )
        };
        let input: Input = serde_json::from_slice(&raw)
            .map_err(|_| anyhow::anyhow!("Invalid payment JSON or unknown fields"))?;
        self.common.run(Some((raw, source)), |_| Ok(input))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PaymentSettings {
    accounts: BTreeMap<String, Credentials>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    account_id: String,
    payment_token_file: PathBuf,
}
impl Common {
    fn credential(&self, from: &str) -> Result<PathBuf> {
        let (name, path) = self.location.payment_settings()?;
        if let Some(file) = &self.payment_token_file {
            return Ok(file.clone());
        }
        let raw = read_private(&path, 65536)
            .context("Missing or unsafe payments.toml; provide --payment-token-file")?;
        let settings: PaymentSettings = toml::from_str(std::str::from_utf8(&raw)?)
            .map_err(|_| anyhow::anyhow!("Invalid payments.toml"))?;
        let entry = settings
            .accounts
            .get(name)
            .context("No payment token configured for profile")?;
        ensure!(entry.account_id == from, "Payment profile account mismatch");
        Ok(path
            .parent()
            .context("Invalid payment configuration path")?
            .join(&entry.payment_token_file))
    }

    fn run(
        self,
        source: Option<(Vec<u8>, Value)>,
        make: impl FnOnce(Date) -> Result<Input>,
    ) -> Result<()> {
        let resolved = self.location.resolve()?;
        let from = &resolved.local.account;
        let today = bank::today()?;
        let mut summary = serde_json::json!({"status":"preview","currency":"CZK"});
        let mut batch = prepare(make(today)?, from, today)?;
        if let Some((raw, mut metadata)) = source {
            metadata["sha256"] = sha(&raw).into();
            metadata["md5"] = format!("{:x}", md5::compute(&raw)).into();
            metadata["bytes"] = raw.len().into();
            for key in ["sha256", "md5", "bytes"] {
                summary[format!("input_{key}")] = metadata[key].clone();
            }
            batch.source = metadata;
        }
        let xml = batch.xml.as_bytes();
        let digest = sha(xml);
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
        if !self.dry {
            if self.confirm_sha256.is_some() {
                ensure!(
                    self.confirm_sha256.as_deref() == Some(&digest),
                    "Review the batch and confirm the exact XML SHA-256"
                );
            }
            return submit::submit(
                &resolved.local,
                resolved.token_file.as_deref(),
                &self.credential(from)?,
                &batch,
                today,
                &mut summary,
            );
        }
        println!("{summary}");
        Ok(())
    }
}
