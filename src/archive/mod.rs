//! Private SQLite archive. Every command holds the same advisory lock as the old writer.
mod bank;
mod config;
mod diagnostics;
mod import;
mod payments;
mod pdf;
pub use payments::{PaymentJson, Payments};
mod statements;
mod sync;

use crate::client::api::{bank_date, scalar};
use anyhow::{Context, Result, ensure};
use chrono::NaiveDate as Date;
pub use config::Location;
pub use diagnostics::DiagnosticArgs;
pub use import::Import;
use rusqlite::{Connection, params};
use serde_json::Value;
pub use statements::{Coverage, Statements};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
pub use sync::SyncArgs;

pub struct Local {
    pub account: String,
    pub data_dir: PathBuf,
}

pub struct Archive {
    pub db: Connection,
    _locks: Vec<File>,
}
fn owned(meta: &fs::Metadata) -> bool {
    // SAFETY: getuid takes no arguments and returns the process real uid.
    meta.uid() == unsafe { libc::getuid() }
}
fn private(meta: &fs::Metadata) -> bool {
    owned(meta) && meta.mode() & 0o077 == 0
}
fn private_file(path: &Path, create: bool) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && private(&m) && m.nlink() == 1,
        "Expected a private regular file"
    );
    Ok(f)
}
fn reject_symlink_components(path: &Path) -> Result<()> {
    for component in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        ensure!(
            !component.symlink_metadata()?.is_symlink(),
            "Unsafe archive directory"
        );
    }
    Ok(())
}

impl Local {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=10).contains(&self.account.len())
                && self.account.bytes().all(|b| b.is_ascii_digit())
                && !self.account.trim_start_matches('0').is_empty(),
            "Invalid account number"
        );
        reject_symlink_components(&self.data_dir)?;
        let m = self.data_dir.symlink_metadata()?;
        ensure!(
            m.is_dir() && private(&m),
            "Expected an owner-only archive directory"
        );
        Ok(())
    }
    fn path(&self, ext: &str) -> PathBuf {
        self.data_dir.join(format!("{}.{ext}", self.account))
    }
    pub fn existing(&self) -> Result<Archive> {
        self.open(false)
    }
    fn open(&self, create: bool) -> Result<Archive> {
        self.validate()?;
        // The bank treats padded and unpadded IDs as one account. Serialize
        // both spellings, retaining the deployed writer's exact lock name.
        let canonical = self.account.trim_start_matches('0');
        let mut locks = Vec::new();
        for name in [canonical, self.account.as_str()] {
            let lock = private_file(&self.data_dir.join(format!("{name}.lock")), true)?;
            lock.try_lock().context("Account writer busy")?;
            locks.push(lock);
            if canonical == self.account {
                break;
            }
        }
        for width in canonical.len()..=10 {
            let alias = format!("{canonical:0>width$}");
            if alias != self.account {
                ensure!(
                    !self.data_dir.join(format!("{alias}.sqlite")).try_exists()?,
                    "Archive already exists under a different account spelling"
                );
            }
        }
        let path = self.path("sqlite");
        private_file(&path, create)?;
        let mut db = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(std::time::Duration::from_secs(10))?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA temp_store=MEMORY;",
        )?;
        migrate(&mut db, &self.account)?;
        Ok(Archive { db, _locks: locks })
    }
    pub fn export(&self, db: &Connection) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(&self.data_dir)?;
        let mut q = db.prepare("SELECT json,amount,currency FROM transactions ORDER BY day,id")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let mut event: Value = serde_json::from_str(&r.get::<_, String>(0)?)?;
            ensure!(event.is_object(), "Invalid event");
            event["amount"] = r.get::<_, Option<String>>(1)?.into();
            event["currency"] = r.get::<_, Option<String>>(2)?.into();
            serde_json::to_writer(&mut tmp, &event)?;
            writeln!(tmp)?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(self.path("jsonl")).map_err(|e| e.error)?;
        File::open(&self.data_dir)?.sync_all()?;
        Ok(())
    }
}

const DETAILS: &[&str] = &[
    "vs",
    "ss",
    "counter_account",
    "counter_account_name",
    "bank_code",
    "message",
    "comment",
    "booking_date",
];
fn verify_legacy_account(db: &Connection, account: &str) -> Result<()> {
    // Deserialize only the envelope. Large transaction lists stay unallocated.
    #[derive(serde::Deserialize)]
    struct Payload {
        #[serde(rename = "accountStatement")]
        statement: Statement,
    }
    #[derive(serde::Deserialize)]
    struct Statement {
        info: Value,
    }
    let mut q = db.prepare("SELECT raw FROM periods")?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        let payload: Payload = serde_json::from_slice(row.get_ref(0)?.as_blob()?)
            .map_err(|_| anyhow::anyhow!("Invalid archived period"))?;
        verify_account(&payload.statement.info, account)?;
    }
    Ok(())
}

fn verify_account(info: &Value, account: &str) -> Result<()> {
    let actual = scalar(&info["accountId"]).context("Missing account")?;
    ensure!(
        !actual.is_empty()
            && actual.trim_start_matches('0') == account.trim_start_matches('0')
            && scalar(&info["bankId"]).as_deref() == Some("2010"),
        "Bank account mismatch"
    );
    Ok(())
}

fn migrate(db: &mut Connection, account: &str) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute_batch("
    CREATE TABLE IF NOT EXISTS periods(start TEXT NOT NULL,end TEXT NOT NULL,raw BLOB NOT NULL,observed_utc INTEGER NOT NULL,count INTEGER NOT NULL,PRIMARY KEY(start,end));
    CREATE TABLE IF NOT EXISTS period_revisions(start TEXT NOT NULL,end TEXT NOT NULL,raw BLOB NOT NULL,observed_utc INTEGER NOT NULL,count INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS transactions(id INTEGER PRIMARY KEY,day TEXT NOT NULL,json TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS state(key TEXT PRIMARY KEY,value TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS csv_sources(sha256 TEXT PRIMARY KEY,source_path TEXT NOT NULL,account_label TEXT NOT NULL,row_count INTEGER NOT NULL,first_day TEXT,last_day TEXT);
    CREATE TABLE IF NOT EXISTS csv_originals(sha256 TEXT PRIMARY KEY REFERENCES csv_sources(sha256),raw BLOB NOT NULL);
    CREATE TABLE IF NOT EXISTS csv_movements(source_sha256 TEXT NOT NULL REFERENCES csv_sources(sha256),source_row INTEGER NOT NULL,day TEXT NOT NULL,amount TEXT NOT NULL,currency TEXT NOT NULL,fields_json TEXT NOT NULL,PRIMARY KEY(source_sha256,source_row));
    CREATE INDEX IF NOT EXISTS csv_movements_day ON csv_movements(day);")?;
    tx.execute(
        "INSERT OR IGNORE INTO state VALUES('archive_account',?)",
        [account],
    )?;
    ensure!(
        tx.query_row(
            "SELECT value FROM state WHERE key='archive_account'",
            [],
            |r| r.get::<_, String>(0)
        )? == account,
        "Wrong archive account"
    );
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!((0..=1).contains(&version), "Unsupported archive version");
    if version == 0 {
        verify_legacy_account(&tx, account)?;
        for table in ["transactions", "csv_movements"] {
            let mut names = DETAILS.to_vec();
            if table == "transactions" {
                names.extend(["amount", "currency", "instruction_id"])
            }
            for name in names {
                tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {name} TEXT"))?;
            }
            let sql = if table == "transactions" {
                "SELECT id,day,json FROM transactions"
            } else {
                "SELECT rowid,day,fields_json FROM csv_movements"
            };
            let mut q = tx.prepare(sql)?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let key = r.get(0)?;
                let day = r.get(1)?;
                let v: Value = serde_json::from_str(&r.get::<_, String>(2)?)?;
                ensure!(v.is_object(), "Malformed archived row");
                if table == "transactions" {
                    project_api(&tx, key, day, &v)?
                } else {
                    project_csv(&tx, key, day, &v)?
                }
            }
        }
        tx.execute_batch("PRAGMA user_version=1")?;
    }
    tx.commit()?;
    Ok(())
}

fn project_api(db: &Connection, id: i64, day: Date, event: &Value) -> Result<()> {
    let fields = event.get("fields").unwrap_or(event);
    ensure!(fields.is_object(), "Malformed transaction fields");
    let col = |i: u8| scalar(&fields[format!("column{i}")]["value"]).filter(|s| !s.is_empty());
    if let Some(key) = event.get("id") {
        ensure!(
            scalar(key).and_then(|s| s.parse::<i64>().ok()) == Some(id),
            "Event ID mismatch"
        );
    }
    if let Some(key) = col(22) {
        ensure!(key.parse::<i64>()? == id, "Movement ID mismatch")
    }
    if let Some(date) = fields["column0"].get("value") {
        ensure!(bank_date(date) == Some(day), "Movement date mismatch")
    }
    let amount = col(1).or_else(|| scalar(&event["amount"]));
    if let Some(s) = &amount {
        s.parse::<serde_json::Number>()?;
    }
    // Old Python events copied column2 into the envelope currency. Never trust it.
    let currency = col(14).filter(|s| valid_currency(s));
    db.prepare_cached(
        "UPDATE transactions SET amount=?, currency=?, vs=?, ss=?,
         counter_account=?, counter_account_name=?, bank_code=?, message=?,
         comment=?, booking_date=?, instruction_id=? WHERE id=?",
    )?
    .execute(params![
        amount,
        currency,
        col(5),
        col(6),
        col(2),
        col(10),
        col(3),
        col(16),
        col(25),
        day,
        col(17),
        id,
    ])?;
    Ok(())
}
fn valid_currency(s: &str) -> bool {
    s.len() == 3 && s.bytes().all(|b| b.is_ascii_uppercase())
}
fn project_csv(db: &Connection, key: i64, day: Date, v: &Value) -> Result<()> {
    let field = |name: &str| v[name].as_str().filter(|s| !s.is_empty());
    db.prepare_cached(
        "UPDATE csv_movements SET vs=?, ss=?, counter_account=?,
         counter_account_name=?, bank_code=?, message=?, comment=?,
         booking_date=? WHERE rowid=?",
    )?
    .execute(params![
        field("VS"),
        field("SS"),
        field("Protiúčet").or_else(|| field("Číslo protiúčtu")),
        field("Název protiúčtu"),
        field("Kód banky").or_else(|| field("Kód banky protiúčtu")),
        field("Zpráva pro příjemce"),
        field("Komentář").or_else(|| field("Poznámka")),
        day,
        key,
    ])?;
    Ok(())
}
