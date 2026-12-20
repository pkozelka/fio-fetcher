//! Month coverage comes from verified files. Only official by-id metadata
//! can bind a missing month to the bank's annual statement number.
use super::bank::{Request, Source, today};
use super::*;
use chrono::{Datelike, Months};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::json;

#[derive(clap::Args)]
pub struct Statements {
    #[command(flatten)]
    local: Local,
    #[command(flatten)]
    source: Source,
    /// Existing private per-account PDF directory (default DATA_DIR/ACCOUNT).
    #[arg(long)]
    pdf_dir: Option<PathBuf>,
    /// Earliest month to consider, YYYY-MM (inclusive).
    #[arg(long, default_value="1990-01", value_parser=parse_month)]
    from_month: Date,
    /// Verify the mapping without attempting a PDF download.
    #[arg(long)]
    metadata_only: bool,
    /// Optional private official by-id JSON for an otherwise unresolved month.
    #[arg(long)]
    statement_info: Option<PathBuf>,
    /// Synthetic Prague date, only for offline fixture replay.
    #[arg(long, requires = "response_file")]
    as_of: Option<Date>,
}

fn parse_month(s: &str) -> Result<Date> {
    let month: Date = format!("{s}-01").parse()?;
    ensure!(
        (1990..=9999).contains(&month.year()) && month.format("%Y-%m").to_string() == s,
        "Expected YYYY-MM from 1990"
    );
    Ok(month)
}

fn eligible(day: Date) -> Date {
    day.with_day(1).unwrap() - Months::new(if day.day() >= 3 { 1 } else { 2 })
}

fn schema(db: &Connection) -> Result<()> {
    db.execute_batch("
    CREATE TABLE IF NOT EXISTS statements(month TEXT PRIMARY KEY,number INTEGER NOT NULL,original BLOB NOT NULL,archived_day TEXT NOT NULL);
    CREATE UNIQUE INDEX IF NOT EXISTS statement_number ON statements(substr(month,1,4),number);
    CREATE TABLE IF NOT EXISTS statement_unavailable(month TEXT PRIMARY KEY,evidence TEXT NOT NULL,recorded_day TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS statement_attempts(day TEXT PRIMARY KEY,month TEXT NOT NULL,number INTEGER NOT NULL,outcome TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS statement_metadata(month TEXT PRIMARY KEY,year INTEGER NOT NULL, number INTEGER NOT NULL, UNIQUE(year,number));")?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    issuer_reference: String,
    confirmed_on: Date,
}

// Preserve the previous archive's explicit dated issuer confirmations.
// No transport or discovery result can create a negative cache entry.
fn confirmed_absent(db: &Connection, month: Date, day: Date) -> Result<bool> {
    let row: Option<(String, Date)> = db
        .query_row(
            "SELECT evidence,recorded_day FROM statement_unavailable WHERE month=?",
            [month],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((raw, recorded)) = row else {
        return Ok(false);
    };
    Ok(serde_json::from_str::<Confirmation>(&raw).is_ok_and(|c| {
        !c.issuer_reference.trim().is_empty()
            && c.confirmed_on >= month + Months::new(1)
            && c.confirmed_on <= recorded
            && recorded <= day
    }))
}

fn reconcile(db: &Connection, month: Date) -> Result<()> {
    db.execute(
        "UPDATE statement_attempts SET outcome='archived' WHERE month=? AND outcome='pending'",
        [month],
    )?;
    db.execute("DELETE FROM statement_unavailable WHERE month=?", [month])?;
    Ok(())
}

fn missing(
    db: &Connection,
    dir: &Path,
    account: &str,
    day: Date,
    first: Date,
) -> Result<Option<Date>> {
    let files = pdf::inventory(dir)?;
    let mut month = eligible(day);
    while month >= first {
        if pdf::present(
            files.get(&month).map_or(&[], Vec::as_slice),
            account,
            month,
            dir,
        )? {
            reconcile(db, month)?;
        } else {
            let backup: Option<(u32, Vec<u8>)> = db
                .query_row(
                    "SELECT number,original FROM statements WHERE month=?",
                    [month],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((id, raw)) = backup {
                pdf::validate(&raw, account, month, dir)
                    .context("Cannot verify saved original; repair required")?;
                pdf::publish(dir, month, id, &raw)?;
                reconcile(db, month)?;
            } else if !confirmed_absent(db, month, day)? {
                return Ok(Some(month));
            }
        }
        month = month - Months::new(1);
    }
    Ok(None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    year: i32,
    id: u32,
}
fn key(info: &Value) -> Result<Key> {
    let number = |name: &str| {
        scalar(&info[name])
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u32>().ok())
    };
    let year = number("yearList")
        .filter(|y| (1990..=9999).contains(y))
        .context("Missing verified statement yearList")?;
    let id = number("idList")
        .filter(|id| (1..=999).contains(id))
        .context("Missing verified statement idList")?;
    Ok(Key {
        year: year as i32,
        id,
    })
}

fn latest(raw: &[u8], account: &str) -> Result<Key> {
    // Section 5.2.6 specifies the request but no response encoding. Only
    // explicit fields can seed a by-id lookup. Never pair a bare ID with now.
    let v: Value = serde_json::from_slice(raw).map_err(|_| {
        let body = raw.trim_ascii();
        let kind = if body.is_empty() {
            "empty"
        } else if body.starts_with(b"<") {
            "markup"
        } else if body
            .iter()
            .all(|c| c.is_ascii_digit() || b"/-;., ".contains(c))
        {
            "unlabelled numeric text"
        } else {
            "unknown encoding"
        };
        anyhow::anyhow!("Unverified lastStatement ({kind}); need labelled year and official number")
    })?;
    ensure!(
        !v.is_number() && !v.is_string(),
        "Unverified scalar lastStatement; no verified year/number pair"
    );
    let info = if let Some(statement) = v.get("accountStatement") {
        &statement["info"]
    } else {
        &v
    };
    if info.get("accountId").is_some() || info.get("bankId").is_some() {
        verify_account(info, account)?
    }
    key(info).context("Unverified lastStatement identity; need explicit yearList and idList")
}

fn binding(raw: &[u8], account: &str) -> Result<(Date, Key)> {
    #[derive(Deserialize)]
    struct Payload {
        #[serde(rename = "accountStatement")]
        statement: Header,
    }
    #[derive(Deserialize)]
    struct Header {
        info: Value,
    }
    let payload: Payload = serde_json::from_slice(raw)
        .map_err(|_| anyhow::anyhow!("Invalid official statement metadata"))?;
    let info = &payload.statement.info;
    verify_account(info, account)?;
    let k = key(info)?;
    let month = bank_date(&info["dateStart"]).context("Missing statement start")?;
    ensure!(
        month.day() == 1
            && month.year() == k.year
            && bank_date(&info["dateEnd"]) == (month + Months::new(1)).pred_opt(),
        "Not a verified calendar month"
    );
    Ok((month, k))
}

fn remember(db: &Connection, month: Date, k: Key) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO statement_metadata VALUES(?,?,?)",
        params![month, k.year, k.id],
    )?;
    ensure!(
        known(db, month)? == Some(k),
        "Conflicting official statement metadata"
    );
    Ok(())
}
fn known(db: &Connection, month: Date) -> Result<Option<Key>> {
    let found = db
        .query_row(
            "SELECT year,number FROM statement_metadata WHERE month=?",
            [month],
            |r| {
                Ok(Key {
                    year: r.get(0)?,
                    id: r.get(1)?,
                })
            },
        )
        .optional()?;
    if let Some(k) = found {
        ensure!(
            k.year == month.year() && (1..=999).contains(&k.id),
            "Invalid saved statement identity"
        )
    }
    Ok(found)
}

impl Statements {
    fn verify_day(&self, day: Date) -> Result<()> {
        ensure!(
            self.source.offline() || today()? == day,
            "Prague date changed; replan on next run"
        );
        Ok(())
    }

    fn lookup_key(&self, db: &Connection, month: Date, day: Date) -> Result<Key> {
        let account = &self.local.account;
        if let Some(path) = &self.statement_info {
            let f = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            let m = f.metadata()?;
            ensure!(
                m.is_file() && private(&m) && m.nlink() == 1,
                "Expected private by-id JSON"
            );
            let (date, k) = binding(&bank::read_limited(f, 128 * 1024 * 1024)?, account)?;
            ensure!(
                date == month,
                "Supplied statement does not cover newest missing month"
            );
            return Ok(k);
        }
        // A verified later statement permits one bounded metadata probe
        // inside its own annual series. Its predecessor need not be monthly.
        let anchor: Option<u32> = db.query_row(
            "SELECT number FROM statement_metadata WHERE year=? AND month>? ORDER BY month LIMIT 1",
            params![month.year(), month], |r|r.get(0),
        ).optional()?;
        if let Some(id) = anchor {
            ensure!(
                (2..=999).contains(&id),
                "No earlier verified annual series; need official by-id JSON"
            );
            Ok(Key {
                year: month.year(),
                id: id - 1,
            })
        } else {
            let raw = self
                .source
                .fetch(db, Request::LastStatement, || self.verify_day(day))?;
            latest(&raw, account)
        }
    }

    fn discover(&self, db: &Connection, month: Date, day: Date) -> Result<Key> {
        if let Some(k) = known(db, month)? {
            return Ok(k);
        }
        let k = self.lookup_key(db, month, day)?;
        let raw = self
            .source
            .fetch(db, Request::StatementInfo(k.year, k.id), || {
                self.verify_day(day)
            })?;
        let (actual, verified) = binding(&raw, &self.local.account)?;
        ensure!(k == verified, "By-id identity mismatch");
        remember(db, actual, k)?;
        ensure!(
            actual == month,
            "Official statement covers a different month; newest gap unresolved, no PDF requested"
        );
        Ok(k)
    }

    pub fn run(self) -> Result<()> {
        let day = self.as_of.unwrap_or(today()?);
        ensure!((1990..=9999).contains(&day.year()), "Invalid statement day");
        let mut archive = self.local.open(true)?;
        let db = &mut archive.db;
        let dir = pdf::directory(&self.local, self.pdf_dir.as_deref())?;
        schema(db)?;
        let Some(month) = missing(db, &dir, &self.local.account, day, self.from_month)? else {
            println!("{}", json!({"attempted":false,"status":"covered"}));
            return Ok(());
        };
        let attempted: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM statement_attempts WHERE day=?)",
            [day],
            |r| r.get(0),
        )?;
        if attempted {
            println!("{}", json!({"attempted":false,"status":"daily_limit"}));
            return Ok(());
        }
        let k = self.discover(db, month, day)?;
        if self.metadata_only {
            println!(
                "{}",
                json!({"attempted":false,"status":"verified","month":month})
            );
            return Ok(());
        }
        let already_saved: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM statements WHERE substr(month,1,4)=? AND number=?)",
            params![k.year.to_string(), k.id],
            |r| r.get(0),
        )?;
        ensure!(
            !already_saved,
            "Official number conflicts with a saved original"
        );
        ensure!(
            Path::new("/usr/bin/pdftotext").is_file(),
            "Poppler pdftotext required"
        );
        let raw = self.source.fetch(db, Request::Statement(k.year, k.id), || {
            self.verify_day(day)?;
            // Recheck after the rate-limit wait in case a file arrived meanwhile.
            let files = pdf::inventory(&dir)?;
            ensure!(
                !pdf::present(
                    files.get(&month).map_or(&[], Vec::as_slice),
                    &self.local.account,
                    month,
                    &dir
                )?,
                "Statement appeared during discovery; replan"
            );
            self.verify_day(day)?;
            db.execute(
                "INSERT INTO statement_attempts VALUES(?,?,?,'pending')",
                params![day, month, k.id],
            )?;
            Ok(())
        });
        let outcome = |status: &str| {
            db.execute(
                "UPDATE statement_attempts SET outcome=? WHERE day=? AND outcome='pending'",
                params![status, day],
            )
        };
        let raw = match raw {
            Ok(bytes) => bytes,
            Err(e) => {
                outcome(
                    e.downcast_ref::<bank::BankError>()
                        .map_or("transient", |e| e.kind()),
                )?;
                return Err(e);
            }
        };
        if let Err(e) = pdf::validate(&raw, &self.local.account, month, &dir) {
            outcome(if e.to_string() == "Malformed PDF" {
                "malformed"
            } else {
                "unverified"
            })?;
            return Err(e);
        }
        // Commit recovery bytes before publication. A crash on either side
        // of the rename is repaired locally before the next network decision.
        db.execute(
            "INSERT INTO statements VALUES(?,?,?,?)",
            params![month, k.id, raw, day],
        )?;
        pdf::publish(&dir, month, k.id, &raw)?;
        reconcile(db, month)?;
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
