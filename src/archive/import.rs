use super::*;
use ring::digest::{SHA256, digest};
use serde_json::json;
use std::io::Read;

#[derive(clap::Args)]
pub struct Import {
    #[command(flatten)]
    location: Location,
    #[arg(long)]
    csv: PathBuf,
    #[arg(long)]
    label: String,
}

// csv accepts unclosed quoted fields at EOF. Reject these before touching SQLite.
fn check_quotes(data: &[u8]) -> Result<()> {
    let mut quoted = false;
    let mut start = true;
    let mut bytes = data
        .strip_prefix(&[0xef, 0xbb, 0xbf])
        .unwrap_or(data)
        .iter()
        .copied()
        .peekable();
    while let Some(b) = bytes.next() {
        if quoted {
            if b == b'"' {
                if bytes.peek() == Some(&b'"') {
                    bytes.next();
                } else {
                    ensure!(
                        matches!(bytes.peek(), None | Some(b';' | b'\r' | b'\n')),
                        "Invalid closing quote"
                    );
                    quoted = false;
                }
            }
        } else {
            quoted = start && b == b'"';
            start = matches!(b, b';' | b'\r' | b'\n');
        }
    }
    ensure!(!quoted, "Unclosed quoted field");
    Ok(())
}

fn parse(data: &[u8]) -> Result<Vec<(Date, String, String, Value)>> {
    check_quotes(data)?;
    let mut reader = csv::ReaderBuilder::new().delimiter(b';').from_reader(data);
    let names = reader.headers()?.clone();
    ensure!(
        names.iter().collect::<std::collections::HashSet<_>>().len() == names.len()
            && ["Datum", "Objem", "Měna"]
                .iter()
                .all(|n| names.iter().any(|s| s == *n)),
        "Invalid CSV header"
    );
    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record?;
        let fields = Value::Object(
            names
                .iter()
                .zip(record.iter())
                .map(|(k, v)| (k.to_owned(), v.into()))
                .collect(),
        );
        let date = fields["Datum"]
            .as_str()
            .unwrap()
            .split_whitespace()
            .collect::<String>();
        let day = Date::parse_from_str(&date, "%d.%m.%Y").or_else(|_| date.parse())?;
        let amount = fields["Objem"]
            .as_str()
            .unwrap()
            .split_whitespace()
            .collect::<String>()
            .replace(',', ".");
        let amount = amount.strip_prefix('+').unwrap_or(&amount);
        amount.parse::<serde_json::Number>()?;
        let currency = fields["Měna"].as_str().unwrap().trim();
        ensure!(valid_currency(currency), "Invalid CSV currency");
        rows.push((day, amount.to_owned(), currency.to_owned(), fields));
    }
    Ok(rows)
}

impl Import {
    pub fn run(self) -> Result<()> {
        let local = self.location.resolve()?.local;
        local.validate()?;
        let path = self.csv.canonicalize()?;
        let rel = path
            .strip_prefix(local.data_dir.canonicalize()?)?
            .to_str()
            .context("Invalid source path")?;
        let pattern = regex::Regex::new(r"^Pohyby_na_uctu-([0-9]{1,10})_[0-9]{8}-[0-9]{8}\.csv$")?;
        ensure!(
            pattern
                .captures(
                    path.file_name()
                        .unwrap_or_default()
                        .to_str()
                        .unwrap_or_default()
                )
                .is_some_and(|c| c[1] == local.account),
            "Wrong CSV account or filename"
        );
        let mut raw = Vec::new();
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.csv)?;
        let m = file.metadata()?;
        ensure!(m.is_file() && private(&m), "Expected owner-only CSV");
        const MAX: u64 = 32 * 1024 * 1024;
        file.take(MAX + 1).read_to_end(&mut raw)?;
        ensure!(raw.len() <= MAX as usize, "CSV too large");
        let rows = parse(&raw).map_err(|_| anyhow::anyhow!("Invalid CSV; no rows imported"))?;
        let hash: String = digest(&SHA256, &raw)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let first = rows.iter().map(|r| r.0).min();
        let last = rows.iter().map(|r| r.0).max();
        let mut archive = local.open(true)?;
        let tx = archive.db.transaction()?;
        let new=tx.execute("INSERT INTO csv_sources(sha256,source_path,account_label,row_count,first_day,last_day) VALUES(?,?,?,?,?,?) ON CONFLICT(sha256) DO NOTHING",params![hash,rel,self.label,rows.len(),first,last])?;
        // Old imports have only a digest. A matching re-import can safely supply the original.
        tx.execute(
            "INSERT INTO csv_originals(sha256,raw) VALUES(?,?) ON CONFLICT(sha256) DO NOTHING",
            params![hash, raw],
        )?;
        if new == 1 {
            let mut insert=tx.prepare("INSERT INTO csv_movements(source_sha256,source_row,day,amount,currency,fields_json) VALUES(?,?,?,?,?,?)")?;
            for (i, (day, amount, currency, fields)) in rows.iter().enumerate() {
                insert.execute(params![
                    hash,
                    i + 1,
                    day,
                    amount,
                    currency,
                    fields.to_string()
                ])?;
                project_csv(&tx, tx.last_insert_rowid(), *day, fields)?;
            }
        }
        let count: usize = tx.query_row(
            "SELECT count(*) FROM csv_movements WHERE source_sha256=?",
            [hash],
            |r| r.get(0),
        )?;
        ensure!(count == rows.len(), "Stored CSV row count mismatch");
        tx.commit()?;
        println!(
            "{}",
            json!({"inserted":new*count,"rows_in_source":count,"first_activity":first,"last_activity":last})
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_csv() {
        let source = |row: &str| {
            parse(format!("Datum;Objem;Měna;Komentář\n2026-01-02;1,30;EUR;{row}").as_bytes())
        };
        assert!(source("\"missing end").is_err());
        assert!(source("\"x\"extra").is_err());
        assert_eq!(
            source("\"a;\"\"b\"\"\nc\"").unwrap()[0].3["Komentář"],
            "a;\"b\"\nc"
        );
    }
}
