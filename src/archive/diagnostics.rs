//! Offline diagnostics read a consistent database snapshot without invoking migration or Fio.
use super::*;
use chrono::Utc;
use rusqlite::OptionalExtension;
use serde_json::json;

#[derive(clap::Args)]
pub struct DiagnosticArgs {
    #[command(flatten)]
    location: Location,
    /// Optional token file to check for accessibility (its contents are never read).
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Fail when coverage or the last successful observation is older than this.
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u32).range(0..=365))]
    max_age_days: u32,
}

impl DiagnosticArgs {
    pub fn run(self) -> Result<()> {
        let resolved = self.location.resolve()?;
        let credential = self.token_file.or(resolved.token_file);
        let token_access = match credential {
            None => "not_checked",
            Some(path) if bank::open_credential(&path).is_ok() => "readable",
            Some(_) => "inaccessible",
        };
        let report = resolved.local.diagnose(true, self.max_age_days)?;
        println!(
            "{}",
            json!({"archive": report, "credential_access": token_access})
        );
        ensure!(
            token_access != "inaccessible",
            "Credential file is inaccessible"
        );
        ensure!(report["fresh"] == true, "Archive data is missing or stale");
        Ok(())
    }
}

impl Location {
    pub fn status(self) -> Result<()> {
        println!("{}", self.resolve()?.local.diagnose(false, 2)?);
        Ok(())
    }
}

impl Local {
    pub(super) fn read_only(&self) -> Result<Connection> {
        self.validate()?;
        let path = self.path("sqlite");
        let meta = path
            .symlink_metadata()
            .context("Private archive not found")?;
        ensure!(
            meta.is_file() && private(&meta) && meta.nlink() == 1,
            "Expected a private regular archive"
        );
        let db = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(db)
    }

    fn diagnose(&self, check_integrity: bool, max_age_days: u32) -> Result<Value> {
        let mut db = self.read_only()?;
        let tx = db.transaction()?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!((0..=1).contains(&version), "Unsupported archive version");
        if check_integrity {
            let checked: String = tx.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
            ensure!(checked == "ok", "Archive integrity check failed");
        }
        let stored: Option<String> = tx
            .query_row(
                "SELECT value FROM state WHERE key='archive_account'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(
            stored.as_deref() == Some(self.account.as_str()) || (version == 0 && stored.is_none()),
            "Archive account identity is missing or does not match"
        );
        let mut query = tx.prepare("SELECT start,end FROM periods ORDER BY start,end")?;
        let periods = query.query_map([], |r| Ok((r.get::<_, Date>(0)?, r.get::<_, Date>(1)?)))?;
        let mut windows: Vec<(Date, Date)> = Vec::new();
        for row in periods {
            let (start, end) = row?;
            ensure!(start <= end, "Invalid archive coverage window");
            if let Some(last) = windows.last_mut()
                && (start - last.1).num_days() <= 1
            {
                last.1 = last.1.max(end);
            } else {
                windows.push((start, end));
            }
        }
        let last_observed: Option<i64> =
            tx.query_row("SELECT max(observed_utc) FROM periods", [], |r| r.get(0))?;
        let total: u64 = tx.query_row("SELECT count(*) FROM transactions", [], |r| r.get(0))?;
        let last_success = last_observed.and_then(|ts| chrono::DateTime::from_timestamp(ts, 0));
        let now = Utc::now();
        let today = bank::today()?;
        let max_age = i64::from(max_age_days);
        let fresh = windows
            .last()
            .is_some_and(|&(_, end)| (0..=max_age).contains(&(today - end).num_days()))
            && last_success
                .is_some_and(|t| (0..=max_age * 86400).contains(&(now - t).num_seconds()));
        Ok(json!({
            "schema_version": version, "coverage": windows, "transaction_count": total,
            "account_identity": if stored.is_some() { "matches" } else { "unknown_legacy" },
            "last_observed_utc": last_success,
            "fresh": fresh,
            "max_age_days": max_age_days,
            "integrity": if check_integrity { "ok" } else { "not_checked" },
        }))
    }
}
