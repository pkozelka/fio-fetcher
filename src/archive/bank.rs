use super::*;
use chrono::Utc;
use rusqlite::OptionalExtension;
use std::io::Read;
use std::time::Duration;

#[derive(clap::Args)]
#[group(multiple = false)]
pub struct Source {
    /// Owner-held read-only Fio credential.
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Offline replay. Supply a JSON file for sync or a fixture directory for statements.
    #[arg(long)]
    response_file: Option<PathBuf>,
}

impl Source {
    pub(super) fn resolved(&self, configured: Option<PathBuf>) -> Result<Self> {
        if self.offline() {
            return Ok(Self {
                token_file: None,
                response_file: self.response_file.clone(),
            });
        }
        let token_file = self.token_file.clone().or(configured).context(
            "Specify --token-file or --response-file, or configure an account token_file",
        )?;
        Ok(Self {
            token_file: Some(token_file),
            response_file: None,
        })
    }
}

pub fn today() -> Result<Date> {
    crate::client::api::prague_date(Utc::now().timestamp_millis())
        .context("Europe/Prague zoneinfo required")
}
pub(super) fn read_limited(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|_| anyhow::anyhow!("Response read failed"))?;
    ensure!(data.len() as u64 <= limit, "Response too large");
    Ok(data)
}
pub(super) fn open_credential(path: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file()
            && owned(&m)
            && (private(&m)
                || path
                    .canonicalize()?
                    .ancestors()
                    .skip(1)
                    .any(|p| p.metadata().is_ok_and(|m| private(&m)))),
        "Expected an owner-held private credential"
    );
    Ok(f)
}
pub(super) fn token(path: &Path) -> Result<String> {
    let bytes = read_limited(open_credential(path)?, 256)?;
    let t = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow::anyhow!("Invalid credential"))?
        .trim();
    ensure!(
        t.len() == 64 && t.bytes().all(|c| c.is_ascii_alphanumeric()),
        "Invalid credential"
    );
    Ok(t.to_owned())
}
pub enum Request {
    Period(Date, Date),
    LastStatement,
    StatementInfo(i32, u32),
    Statement(i32, u32),
}
pub fn status_error(status: u16) -> &'static str {
    match status {
        401 | 403 | 500 => "authentication or inactive token",
        422 => "history locked",
        409 | 429 => "rate limited",
        404 => "unverified request or statement",
        _ => "unexpected bank response",
    }
}
fn now() -> f64 {
    Utc::now().timestamp_millis() as f64 / 1000.0
}
fn delay(last: f64, time: f64) -> Result<Duration> {
    ensure!(
        last.is_finite() && last <= time + 1.0,
        "Invalid archive request clock"
    );
    Ok(Duration::from_secs_f64((last + 31.0 - time).max(0.0)))
}
// Called under the account writer lock before every live request, even
// metadata reads. A network failure must not refund the rate-limit slot.
fn reserve(
    db: &Connection,
    clock: impl Fn() -> f64,
    wait: impl FnOnce(Duration),
    before: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let last: Option<String> = db
        .query_row(
            "SELECT value FROM state WHERE key='last_request'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(last) = last {
        wait(delay(last.parse()?, clock())?)
    }
    before()?;
    db.execute(
        "INSERT OR REPLACE INTO state VALUES('last_request',?)",
        [clock().to_string()],
    )?;
    Ok(())
}

impl Source {
    pub fn offline(&self) -> bool {
        self.response_file.is_some()
    }
    pub fn fetch(
        &self,
        db: &Connection,
        request: Request,
        before: impl FnOnce() -> Result<()>,
    ) -> Result<Vec<u8>> {
        const LIMIT: u64 = 128 * 1024 * 1024;
        if let Some(path) = &self.response_file {
            before()?;
            let file = match request {
                Request::Period(..) => path.clone(),
                Request::LastStatement => path.join("lastStatement"),
                Request::StatementInfo(year, id) => path.join(format!("{year}-{id}.json")),
                Request::Statement(year, id) => path.join(format!("{year}-{id}.pdf")),
            };
            let f = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(file)?;
            ensure!(
                f.metadata()?.is_file(),
                "Expected a regular offline response"
            );
            let bytes = read_limited(f, LIMIT)?;
            // Reserved offline fixture, never interpreted in a live response.
            if bytes.trim_ascii() == b"HTTP 422" {
                return Err(BankError(422).into());
            }
            return Ok(bytes);
        }
        let secret = token(self.token_file.as_ref().context("Missing credential")?)?;
        let suffix = match request {
            Request::Period(a, b) => format!("periods/{secret}/{a}/{b}/transactions.json"),
            Request::LastStatement => format!("lastStatement/{secret}/statement"),
            Request::StatementInfo(year, id) => {
                format!("by-id/{secret}/{year}/{id}/transactions.json")
            }
            Request::Statement(year, id) => format!("by-id/{secret}/{year}/{id}/transactions.pdf"),
        };
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(40))
            .build()?;
        reserve(db, now, std::thread::sleep, before)?;
        let response = client
            .get(format!("https://fioapi.fio.cz/v1/rest/{suffix}"))
            .send()
            .map_err(|_| anyhow::anyhow!("Bank network failure"))?;
        let code = response.status().as_u16();
        if code != 200 {
            return Err(BankError(code).into());
        }
        read_limited(response, LIMIT)
    }
}

#[derive(Debug)]
pub struct BankError(u16);
impl BankError {
    pub fn locked(error: &anyhow::Error) -> bool {
        matches!(error.downcast_ref::<Self>(), Some(Self(422)))
    }
    pub fn kind(&self) -> &'static str {
        status_error(self.0)
    }
}
impl std::fmt::Display for BankError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.0, self.kind())
    }
}
impl std::error::Error for BankError {}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persisted_request_spacing() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE state(key TEXT PRIMARY KEY,value TEXT NOT NULL)")
            .unwrap();
        let clock = std::cell::Cell::new(100.0);
        for expected in [100.0, 131.0, 162.0] {
            reserve(
                &db,
                || clock.get(),
                |d| clock.set(clock.get() + d.as_secs_f64()),
                || Ok(()),
            )
            .unwrap();
            assert_eq!(clock.get(), expected);
            clock.set(clock.get() + 0.5);
        }
        let failed = reserve(&db, || clock.get(), |_| {}, || anyhow::bail!("day changed"));
        assert!(failed.is_err());
        assert_eq!(
            db.query_row(
                "SELECT value FROM state WHERE key='last_request'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "162"
        );
    }
    #[test]
    fn rate_and_status() {
        assert_eq!(delay(90.5, 91.0).unwrap().as_millis(), 30500);
        assert!(delay(500.0, 1.0).is_err());
        assert_eq!(status_error(422), "history locked");
        assert_eq!(status_error(500), status_error(401));
        assert_eq!(status_error(409), status_error(429));
        for code in [401, 403, 404, 409, 422, 429, 500, 502, 503] {
            let error = anyhow::Error::new(BankError(code));
            assert_eq!(
                error.downcast_ref::<BankError>().unwrap().kind(),
                status_error(code)
            );
            assert_eq!(
                error.to_string(),
                format!("HTTP {code}: {}", status_error(code))
            );
        }
    }
}
