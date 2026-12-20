use super::*;
use chrono::Utc;
use rusqlite::OptionalExtension;
use std::io::Read;
use std::time::Duration;

#[derive(clap::Args)]
#[group(required = true, multiple = false)]
pub struct Source {
    /// Owner-held read-only Fio credential.
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Offline replay of one response. Never reads a token or contacts the bank.
    #[arg(long)]
    response_file: Option<PathBuf>,
}

pub fn today() -> Result<Date> {
    crate::client::api::prague_date(Utc::now().timestamp_millis())
        .context("Europe/Prague zoneinfo required")
}
fn read_limited(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|_| anyhow::anyhow!("Response read failed"))?;
    ensure!(data.len() as u64 <= limit, "Response too large");
    Ok(data)
}
fn token(path: &Path) -> Result<String> {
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
    let bytes = read_limited(f, 256)?;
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
            return read_limited(File::open(path)?, LIMIT);
        }
        let secret = token(self.token_file.as_ref().context("Missing credential")?)?;
        let suffix = match request {
            Request::Period(a, b) => format!("periods/{secret}/{a}/{b}/transactions.json"),
            Request::Statement(year, id) => format!("by-id/{secret}/{year}/{id}/transactions.pdf"),
        };
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(40))
            .build()?;
        let last: Option<String> = db
            .query_row(
                "SELECT value FROM state WHERE key='last_request'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(last) = last {
            std::thread::sleep(delay(last.parse()?, now())?)
        }
        before()?;
        db.execute(
            "INSERT OR REPLACE INTO state VALUES('last_request',?)",
            [now().to_string()],
        )?;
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
#[cfg(test)]
mod tests {
    use super::*;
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

#[derive(Debug)]
pub struct BankError(u16);
impl BankError {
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
