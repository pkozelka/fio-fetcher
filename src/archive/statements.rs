//! Month coverage comes from verified files. Only official by-id metadata
//! can bind a missing month to the bank's annual statement number.
mod coverage;
mod ranges;
use super::bank::{Request, Source, today};
use super::*;
use chrono::{Datelike, Months};
pub use coverage::Coverage;
use pdf::Document;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::json;

#[derive(clap::Args)]
pub struct Statements {
    #[command(flatten)]
    location: Location,
    #[command(flatten)]
    source: Source,
    /// Existing private per-account PDF directory (default DATA_DIR/ACCOUNT).
    #[arg(long)]
    pdf_dir: Option<PathBuf>,
    /// Earliest month to consider, YYYY-MM (inclusive).
    #[arg(long, default_value="1990-01", value_parser=parse_month)]
    from_month: Date,
    /// Also archive verified latest originals spanning 2–12 complete months.
    #[arg(long)]
    multi_month: bool,
    /// Verify the mapping without attempting a PDF download.
    #[arg(long)]
    metadata_only: bool,
    /// Retry the specific blocked request after manually unlocking history in Fio.
    #[arg(long)]
    retry_locked: bool,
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
    CREATE TABLE IF NOT EXISTS statement_locks(
        source TEXT NOT NULL, target TEXT NOT NULL, day TEXT NOT NULL,
        PRIMARY KEY(source,target)
    );
    CREATE TABLE IF NOT EXISTS statements(month TEXT PRIMARY KEY,number INTEGER NOT NULL,original BLOB NOT NULL,archived_day TEXT NOT NULL);
    CREATE UNIQUE INDEX IF NOT EXISTS statement_number ON statements(substr(month,1,4),number);
    CREATE TABLE IF NOT EXISTS statement_unavailable(month TEXT PRIMARY KEY,evidence TEXT NOT NULL,recorded_day TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS statement_attempts(day TEXT PRIMARY KEY,month TEXT NOT NULL,number INTEGER NOT NULL,outcome TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS statement_metadata(month TEXT PRIMARY KEY,year INTEGER NOT NULL, number INTEGER NOT NULL, UNIQUE(year,number));
    CREATE TABLE IF NOT EXISTS statement_ranges(
        start TEXT NOT NULL, end TEXT NOT NULL, year INTEGER NOT NULL, number INTEGER NOT NULL,
        observed_day TEXT NOT NULL, source TEXT NOT NULL, original BLOB,
        PRIMARY KEY(year,number), UNIQUE(observed_day,source)
    );
    CREATE TABLE IF NOT EXISTS statement_range_receipts(
        year INTEGER NOT NULL, number INTEGER NOT NULL, source TEXT NOT NULL,
        sha256 BLOB NOT NULL CHECK(length(sha256)=32), PRIMARY KEY(year,number),
        FOREIGN KEY(year,number) REFERENCES statement_ranges(year,number)
    );
    CREATE TABLE IF NOT EXISTS statement_latest(
        observed_day TEXT NOT NULL, month TEXT NOT NULL, year INTEGER NOT NULL,
        number INTEGER NOT NULL, source TEXT NOT NULL, PRIMARY KEY(observed_day,source)
    );")?;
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
    mut month: Date,
    verified: &[pdf::Range],
) -> Result<Option<Date>> {
    let files = pdf::inventory(dir)?;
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
                pdf::validate(&raw, account, Document::Month(month), dir)
                    .context("Cannot verify saved original; repair required")?;
                pdf::publish(dir, Document::Month(month), id, &raw)?;
                reconcile(db, month)?;
            } else if !verified.iter().any(|r| r.start <= month && month <= r.end)
                && !confirmed_absent(db, month, day)?
            {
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

// Only an explicit year AND number from lastStatement can bound the
// search. A bare ID, local hint or predecessor can only match an exact gap.
#[derive(Clone, Copy)]
enum Hint {
    Latest(Key),
    Exact(Key),
}

enum Discovery {
    Ready(Date, Key),
    Range(pdf::Range),
    Covered,
    UpToLatest,
    Deferred(&'static str),
}

fn numeric_hint(body: &[u8], requested_year: i32) -> Result<Hint> {
    ensure!(body.len() <= 32, "Oversized numeric lastStatement hint");
    let text = std::str::from_utf8(body)?;
    let fields =
        regex::Regex::new(r"\A([0-9]{1,4})(?:(?:[ \t]*[/;.,-][ \t]*|[ \t]+)([0-9]{1,4}))?\z")?;
    let parts = fields
        .captures(text)
        .context("Unsupported numeric lastStatement layout")?;
    let first = &parts[1];
    let (year, id) = match parts.get(2).map(|m| m.as_str()) {
        None => (None, first),
        Some(second) => {
            let (year, number) = match (first.len(), second.len()) {
                (4, 1..=3) => (first, second),
                (1..=3, 4) => (second, first),
                _ => anyhow::bail!("Ambiguous numeric lastStatement pair"),
            };
            let year = year.parse::<i32>()?;
            ensure!((1990..=9999).contains(&year), "Invalid statement year");
            (Some(year), number)
        }
    };
    ensure!(id.len() <= 3, "Missing bounded statement number");
    let id = id.parse::<u32>()?;
    ensure!(id > 0, "Invalid statement number");
    Ok(match year {
        Some(year) => Hint::Latest(Key { year, id }),
        None => Hint::Exact(Key {
            year: requested_year,
            id,
        }),
    })
}

fn latest(raw: &[u8], account: &str, requested_year: i32) -> Result<Hint> {
    let body = raw.trim_ascii();
    if body.first().is_some_and(u8::is_ascii_digit) {
        return numeric_hint(body, requested_year);
    }
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| anyhow::anyhow!("Unsupported lastStatement encoding"))?;
    let info = if let Some(statement) = v.get("accountStatement") {
        &statement["info"]
    } else {
        &v
    };
    if info.get("accountId").is_some() || info.get("bankId").is_some() {
        verify_account(info, account)?
    }
    let hint = key(info).context("Missing lastStatement identity")?;
    Ok(Hint::Latest(hint))
}

fn binding(raw: &[u8], account: &str) -> Result<(Document, Key)> {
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
    let start = bank_date(&info["dateStart"]).context("Missing statement start")?;
    let end = bank_date(&info["dateEnd"]).context("Missing statement end")?;
    let doc = if start.day() == 1
        && start.year() == k.year
        && Some(end) == (start + Months::new(1)).pred_opt()
    {
        Document::Month(start)
    } else {
        Document::Multi(ranges::checked(start, end, k)?)
    };
    Ok((doc, k))
}

fn remember(db: &Connection, month: Date, k: Key) -> Result<()> {
    // Pre-migration originals may have no corresponding metadata row.
    let conflict: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM statements
         WHERE (month=?1 AND number<>?2)
            OR (substr(month,1,4)=?3 AND number=?2 AND month<>?1)
            UNION ALL SELECT 1 FROM statement_ranges WHERE year=?3 AND number=?2)",
        params![month, k.id, k.year.to_string()],
        |r| r.get(0),
    )?;
    ensure!(
        !conflict,
        "Statement identity conflicts with saved original"
    );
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
    pub fn run(self) -> Result<()> {
        let resolved = self.location.resolve()?;
        let source = self.source.resolved(resolved.token_file)?;
        let pdf_dir = self.pdf_dir.clone().or(resolved.pdf_dir);
        StatementRun {
            opts: &self,
            local: resolved.local,
            source,
            pdf_dir,
        }
        .run()
        .or_else(|error| {
            let Some(wait) = error.downcast_ref::<Waiting>() else {
                return Err(error);
            };
            println!(
                "{}",
                json!({"status":"waiting_for_unlock","attempted":wait.pdf_attempt,
                "request":wait.kind,"cached":wait.cached,"http_status":422})
            );
            Ok(())
        })
    }
}

#[derive(Debug)]
struct Waiting {
    kind: &'static str,
    cached: bool,
    pdf_attempt: bool,
}
impl std::fmt::Display for Waiting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Waiting for manual history unlock")
    }
}
impl std::error::Error for Waiting {}

struct StatementRun<'a> {
    opts: &'a Statements,
    local: Local,
    source: Source,
    pdf_dir: Option<PathBuf>,
}

impl StatementRun<'_> {
    // A lock belongs to one endpoint and official key, never the whole account.
    // Probe the moving latest pointer again tomorrow so new issues remain visible.
    fn fetch(
        &self,
        db: &Connection,
        day: Date,
        request: Request,
        before: impl FnOnce() -> Result<()>,
    ) -> Result<Vec<u8>> {
        let (kind, target) = match request {
            Request::LastStatement => ("latest", "latest".to_owned()),
            Request::StatementInfo(y, n) => ("metadata", format!("info/{y}/{n}")),
            Request::Statement(y, n) => ("pdf", format!("pdf/{y}/{n}")),
            Request::Period(..) => anyhow::bail!("Unexpected statement request"),
        };
        let source = self.provenance();
        let lock: Option<Date> = db
            .query_row(
                "SELECT day FROM statement_locks WHERE source=? AND target=?",
                params![source, target],
                |r| r.get(0),
            )
            .optional()?;
        if !self.opts.retry_locked && lock.is_some_and(|d| kind != "latest" || d == day) {
            return Err(Waiting {
                kind,
                cached: true,
                pdf_attempt: false,
            }
            .into());
        }
        match self.source.fetch(db, request, before) {
            Err(e) if bank::BankError::locked(&e) => {
                db.execute(
                    "INSERT OR REPLACE INTO statement_locks VALUES(?,?,?)",
                    params![source, target, day],
                )?;
                Err(Waiting {
                    kind,
                    cached: false,
                    pdf_attempt: kind == "pdf",
                }
                .into())
            }
            Ok(bytes) => {
                if lock.is_some() {
                    db.execute(
                        "DELETE FROM statement_locks WHERE source=? AND target=?",
                        params![source, target],
                    )?;
                }
                Ok(bytes)
            }
            Err(e) => Err(e),
        }
    }

    fn verify_day(&self, day: Date) -> Result<()> {
        ensure!(
            self.source.offline() || today()? == day,
            "Prague date changed; replan on next run"
        );
        Ok(())
    }

    fn local_hint(&self, db: &Connection, month: Date) -> Result<Option<Key>> {
        let account = &self.local.account;
        if let Some(path) = &self.opts.statement_info {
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
                matches!(date, Document::Month(m) if m == month),
                "Supplied statement does not cover newest missing month"
            );
            return Ok(Some(k));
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
            Ok(Some(Key {
                year: month.year(),
                id: id - 1,
            }))
        } else {
            Ok(None)
        }
    }

    fn verify_key(&self, db: &Connection, k: Key, day: Date) -> Result<Document> {
        // A year alone can sometimes rule out every closed period before a lookup.
        let last_closed = day.with_day(1).unwrap() - Months::new(1);
        ensure!(
            k.year <= last_closed.year(),
            "Statement year has no closed month yet"
        );
        // A new latest pointer still gets through. For an unchanged ID there
        // is no reason to reload metadata en route to a known locked PDF.
        if !self.opts.retry_locked
            && !self.opts.metadata_only
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM statement_locks WHERE source=? AND target=?)",
                params![self.provenance(), format!("pdf/{}/{}", k.year, k.id)],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(Waiting {
                kind: "pdf",
                cached: true,
                pdf_attempt: false,
            }
            .into());
        }
        let raw = self.fetch(db, day, Request::StatementInfo(k.year, k.id), || {
            self.verify_day(day)
        })?;
        let (actual, verified) = binding(&raw, &self.local.account)?;
        ensure!(k == verified, "By-id identity mismatch");
        if matches!(actual, Document::Month(_)) {
            let conflict: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM statement_ranges WHERE year=? AND number=?)",
                params![k.year, k.id],
                |r| r.get(0),
            )?;
            ensure!(!conflict, "Monthly identity conflicts with verified range");
        }
        self.verify_day(day)?;
        Ok(actual)
    }

    fn exact(&self, db: &Connection, month: Date, day: Date, k: Key) -> Result<Key> {
        let Document::Month(actual) = self.verify_key(db, k, day)? else {
            anyhow::bail!("Expected a monthly statement for this lookup");
        };
        Self::match_month(db, month, day, k, actual)
    }

    fn match_month(db: &Connection, month: Date, day: Date, k: Key, actual: Date) -> Result<Key> {
        // A later eligible binding can anchor a subsequent same-year probe.
        if actual > month && actual <= eligible(day) {
            remember(db, actual, k)?;
        }
        ensure!(
            actual == month,
            "Official statement covers a different month; no PDF requested"
        );
        remember(db, month, k)?;
        Ok(k)
    }

    fn provenance(&self) -> &'static str {
        if self.source.offline() {
            "fixture:lastStatement+by-id"
        } else {
            "lastStatement+by-id"
        }
    }

    fn check_bound(&self, db: &Connection, dir: &Path, day: Date, month: Date) -> Result<()> {
        ensure!(
            month <= eligible(day),
            "Latest statement is not eligible yet"
        );
        let newer: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM statement_metadata WHERE month>?
                UNION ALL SELECT 1 FROM statements WHERE month>?)",
            params![month, month],
            |r| r.get(0),
        )?;
        ensure!(
            !newer,
            "Latest statement conflicts with newer verified history"
        );
        for (date, paths) in pdf::inventory(dir)?.range((month + Months::new(1))..) {
            ensure!(
                !pdf::present(paths, &self.local.account, *date, dir)?,
                "Latest statement conflicts with a newer archived file"
            );
        }
        self.verify_day(day)
    }

    // Only today's explicit lastStatement identity plus an independently
    // matched by-id response can narrow the inventory scan.
    fn older_latest(
        &self,
        db: &mut Connection,
        dir: &Path,
        day: Date,
        k: Key,
        month: Date,
    ) -> Result<Date> {
        self.check_bound(db, dir, day, month)?;
        let tx = db.transaction()?;
        remember(&tx, month, k)?;
        tx.execute("DELETE FROM statement_unavailable WHERE month=?", [month])?;
        tx.execute(
            "INSERT INTO statement_latest(observed_day,month,year,number,source)
            VALUES(?,?,?,?,?)",
            params![day, month, k.year, k.id, self.provenance()],
        )?;
        tx.commit()?;
        Ok(month)
    }

    // A fresh explicit latest pointer can identify an intact historical
    // original. Never reuse metadata alone or infer the year of a bare hint.
    fn latest_document(
        &self,
        db: &Connection,
        k: Key,
        day: Date,
        verified: &[pdf::Range],
    ) -> Result<Document> {
        if self.opts.multi_month
            && !self.opts.retry_locked
            && let Some(range) = verified
                .iter()
                .find(|r| r.year == k.year && r.number == k.id && (day - r.end).num_days() >= 90)
        {
            return Ok(Document::Multi(*range));
        }
        self.verify_key(db, k, day)
    }

    fn discover(
        &self,
        db: &mut Connection,
        dir: &Path,
        gap: Option<Date>,
        day: Date,
        verified: &[pdf::Range],
    ) -> Result<Discovery> {
        if self.opts.multi_month
            && self.opts.statement_info.is_none()
            && let Some(range) = ranges::observed(db, day, self.provenance())?
        {
            return Ok(Discovery::Range(range));
        }
        let Some(gap) = gap else {
            // Complete monthly inventory does not imply the latest range is present.
            let raw = self.fetch(db, day, Request::LastStatement, || self.verify_day(day))?;
            if let Hint::Latest(k) = latest(&raw, &self.local.account, eligible(day).year())?
                && let Document::Multi(range) = self.latest_document(db, k, day, verified)?
            {
                ranges::observe(db, range, day, self.provenance())?;
                return Ok(Discovery::Range(range));
            }
            return Ok(Discovery::Covered);
        };
        if let Some(k) = known(db, gap)? {
            return Ok(Discovery::Ready(gap, k));
        }
        let cached: Option<Date> = db
            .query_row(
                "SELECT l.month FROM statement_latest l JOIN statement_metadata m
                ON (l.month,l.year,l.number)=(m.month,m.year,m.number)
             WHERE l.observed_day=? AND l.source=? AND l.month<?",
                params![day, self.provenance(), gap],
                |r| r.get(0),
            )
            .optional()?;
        let bound = if let Some(date) = cached {
            self.check_bound(db, dir, day, date)?;
            date
        } else {
            let hint = if let Some(k) = self.local_hint(db, gap)? {
                Hint::Exact(k)
            } else {
                let raw = self.fetch(db, day, Request::LastStatement, || self.verify_day(day))?;
                latest(&raw, &self.local.account, gap.year())?
            };
            let k = match hint {
                Hint::Latest(k) => k,
                Hint::Exact(k) => return Ok(Discovery::Ready(gap, self.exact(db, gap, day, k)?)),
            };
            let actual = match self.latest_document(db, k, day, verified)? {
                Document::Multi(range) => {
                    ensure!(self.opts.multi_month, "Not a verified calendar month");
                    ranges::observe(db, range, day, self.provenance())?;
                    return Ok(Discovery::Range(range));
                }
                Document::Month(actual) => actual,
            };
            if k.year > gap.year() {
                ensure!(
                    actual < day.with_day(1).unwrap(),
                    "Latest month has not closed"
                );
                return Ok(Discovery::Deferred(if actual > eligible(day) {
                    "prague_cutoff"
                } else {
                    "missing_annual_evidence"
                }));
            }
            if k.year == gap.year() {
                return Ok(Discovery::Ready(
                    gap,
                    Self::match_month(db, gap, day, k, actual)?,
                ));
            }
            self.older_latest(db, dir, day, k, actual)?
        };
        // Re-run the actual directory/backup scan. The latest issued PDF
        // may already be present, or may predate the requested range.
        let Some(month) = missing(
            db,
            dir,
            &self.local.account,
            day,
            self.opts.from_month,
            bound,
            verified,
        )?
        else {
            return Ok(Discovery::UpToLatest);
        };
        if let Some(k) = known(db, month)? {
            return Ok(Discovery::Ready(month, k));
        }
        let Some(k) = self.local_hint(db, month)? else {
            return Ok(Discovery::Deferred("missing_annual_evidence"));
        };
        Ok(Discovery::Ready(month, self.exact(db, month, day, k)?))
    }

    fn run(self) -> Result<()> {
        let day = self.opts.as_of.unwrap_or(today()?);
        ensure!((1990..=9999).contains(&day.year()), "Invalid statement day");
        let mut archive = self.local.open(true)?;
        let db = &mut archive.db;
        let dir = pdf::directory(&self.local, self.pdf_dir.as_deref())?;
        schema(db)?;
        let verified = ranges::recover(db, &dir, &self.local.account, self.provenance())?;
        let gap = missing(
            db,
            &dir,
            &self.local.account,
            day,
            self.opts.from_month,
            eligible(day),
            &verified,
        )?;
        if gap.is_none() && (!self.opts.multi_month || self.opts.from_month > eligible(day)) {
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
        let (doc, k, slot, label) = match self.discover(db, &dir, gap, day, &verified)? {
            Discovery::Ready(month, k) => {
                (Document::Month(month), k, month.to_string(), json!(month))
            }
            Discovery::Covered => {
                println!("{}", json!({"attempted":false,"status":"covered"}));
                return Ok(());
            }
            Discovery::Range(range) => {
                let label = json!({"start":range.start,"end":range.end});
                let status = if range.end.with_day(1).unwrap() > eligible(day) {
                    Some("prague_cutoff")
                } else if range.end < self.opts.from_month {
                    Some("outside_range")
                } else if ranges::present(db, &dir, &self.local.account, range)? {
                    Some("range_present")
                } else {
                    None
                };
                if let Some(status) = status {
                    println!(
                        "{}",
                        json!({"attempted":false,"status":status,"range":label})
                    );
                    return Ok(());
                }
                (
                    Document::Multi(range),
                    Key {
                        year: range.year,
                        id: range.number,
                    },
                    range.stem(),
                    label,
                )
            }
            Discovery::UpToLatest => {
                println!("{}", json!({"attempted":false,"status":"up_to_latest"}));
                return Ok(());
            }
            Discovery::Deferred(reason) => {
                println!(
                    "{}",
                    json!({"attempted":false,"status":"deferred","reason":reason})
                );
                return Ok(());
            }
        };
        if self.opts.metadata_only {
            let field = match doc {
                Document::Month(_) => "month",
                Document::Multi(_) => "range",
            };
            println!(
                "{}",
                json!({"attempted":false,"status":"verified",(field):label})
            );
            return Ok(());
        }
        let already_saved: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM statements WHERE substr(month,1,4)=?1 AND number=?2
             UNION ALL SELECT 1 FROM statement_ranges WHERE year=?1 AND number=?2 AND original IS NOT NULL)",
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
        let raw = self.fetch(db, day, Request::Statement(k.year, k.id), || {
            self.verify_day(day)?;
            // Recheck after the rate-limit wait in case a file arrived meanwhile.
            let present = match doc {
                Document::Month(month) => {
                    let files = pdf::inventory(&dir)?;
                    pdf::present(
                        files.get(&month).map_or(&[], Vec::as_slice),
                        &self.local.account,
                        month,
                        &dir,
                    )?
                }
                Document::Multi(range) => {
                    pdf::range_file(&dir, &self.local.account, range)?.is_some()
                }
            };
            ensure!(!present, "Statement appeared during discovery; replan");
            self.verify_day(day)?;
            db.execute(
                "INSERT INTO statement_attempts VALUES(?,?,?,'pending')",
                params![day, slot, k.id],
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
                if let Some(wait) = e.downcast_ref::<Waiting>() {
                    if wait.pdf_attempt {
                        outcome("waiting_for_unlock")?;
                    }
                    return Err(e);
                }
                outcome(
                    e.downcast_ref::<bank::BankError>()
                        .map_or("transient", |e| e.kind()),
                )?;
                return Err(e);
            }
        };
        // This is the successful response from Request::Statement for the
        // independently verified key above. Detached inventory never enters here.
        if let Err(e) = pdf::validate_response(&raw, &self.local.account, doc, &dir) {
            outcome(if e.to_string() == "Malformed PDF" {
                "malformed"
            } else {
                "unverified"
            })?;
            return Err(e);
        }
        // Commit recovery bytes before publication. A crash on either side
        // of the rename is repaired locally before the next network decision.
        match doc {
            Document::Month(month) => {
                db.execute(
                    "INSERT INTO statements VALUES(?,?,?,?)",
                    params![month, k.id, raw, day],
                )?;
                pdf::publish(&dir, doc, k.id, &raw)?;
                reconcile(db, month)?;
            }
            Document::Multi(range) => {
                ranges::save_response(
                    db,
                    &self.local.account,
                    self.provenance(),
                    day,
                    range,
                    &raw,
                )?;
                pdf::publish_range(&dir, &self.local.account, range, &raw)?;
                ranges::reconcile(db, range)?;
            }
        }
        println!("{}", json!({"attempted":true,"archived":label}));
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_numeric_hints() {
        for text in [
            "7",
            "007\r\n",
            "2024/7",
            "007 / 2024",
            "7;2024",
            "2024-07",
            "2024 7",
            "7.2024",
            "2024,007",
        ] {
            let hint = match latest(text.as_bytes(), "123", 2024).unwrap() {
                Hint::Latest(k) | Hint::Exact(k) => k,
            };
            assert_eq!((hint.year, hint.id), (2024, 7));
        }
        for text in [
            "0",
            "000",
            "0007",
            "2024",
            "7/8",
            "2024/2024",
            "2024/7/1",
            "1989/7",
            "7/0000",
            "7.0",
            "-7",
            "+7",
            "7e1",
            "7\n8",
            "7;;2024",
            "2024-01-31",
            "2024007",
            "7                             /2024",
        ] {
            assert!(latest(text.as_bytes(), "123", 2024).is_err());
        }
    }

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
