//! Only validated monthly originals count towards monthly coverage.
use super::*;
use chrono::Months;
use regex::Regex;
use std::{
    io::Seek,
    os::unix::fs::DirBuilderExt,
    process::{Command, Stdio},
};

pub(super) fn directory(local: &Local, existing: Option<&Path>) -> Result<PathBuf> {
    let dir = if let Some(path) = existing {
        reject_symlink_components(path)?;
        path.to_owned()
    } else {
        let path = local.data_dir.join(&local.account);
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => File::open(&local.data_dir)?.sync_all()?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        path
    };
    let m = dir.symlink_metadata()?;
    ensure!(
        m.is_dir() && private(&m),
        "Expected private account PDF directory"
    );
    Ok(dir)
}

pub(super) fn inventory(dir: &Path) -> Result<std::collections::BTreeMap<Date, Vec<PathBuf>>> {
    let mut files = std::collections::BTreeMap::<Date, Vec<PathBuf>>::new();
    let pattern = Regex::new(r"^([0-9]{4}-[0-9]{2})-.+\.(?i:pdf)$")?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(c) = pattern.captures(name) else {
            continue;
        };
        if let Ok(date) = format!("{}-01", &c[1]).parse() {
            files.entry(date).or_default().push(entry.path())
        }
    }
    Ok(files)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Range {
    pub start: Date,
    pub end: Date,
    pub year: i32,
    pub number: u32,
}

impl Range {
    pub fn stem(self) -> String {
        format!(
            "range-{}_{}_fio-{}-{}",
            self.start, self.end, self.year, self.number
        )
    }
}

#[derive(Clone, Copy)]
pub(super) enum Document {
    Month(Date),
    Multi(Range),
}

pub(super) fn read_original(path: &Path) -> Result<Option<Vec<u8>>> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file()
        || !owned(&m)
        || m.mode() & 0o022 != 0
        || m.nlink() != 1
        || m.len() > 128 * 1024 * 1024
    {
        return Ok(None);
    }
    Ok(Some(bank::read_limited(f, 128 * 1024 * 1024)?))
}

pub(super) fn present(paths: &[PathBuf], account: &str, month: Date, dir: &Path) -> Result<bool> {
    for path in paths {
        let Some(raw) = read_original(path)? else {
            continue;
        };
        match validate(&raw, account, Document::Month(month), dir) {
            Ok(()) => return Ok(true),
            Err(e) if e.is::<std::io::Error>() => return Err(e),
            Err(_) => continue,
        }
    }
    Ok(false)
}

// Filesystem-only recovery also requires the printed official identity.
// Ignore collision suffixes, never accept a monthly filename as a range.
pub(super) fn range_file(dir: &Path, account: &str, range: Range) -> Result<Option<Vec<u8>>> {
    find_range(dir, account, range, None)
}

// The caller has validated these exact bytes. A detached file with no
// printed identity can suppress publication only by matching them verbatim.
pub(super) fn publish_range(
    dir: &Path,
    account: &str,
    range: Range,
    verified: &[u8],
) -> Result<()> {
    if let Some(file) = find_range(dir, account, range, Some(verified))? {
        ensure!(file == verified, "Saved range and archive file disagree");
        return Ok(());
    }
    publish(dir, Document::Multi(range), range.number, verified)
}

fn find_range(
    dir: &Path,
    account: &str,
    range: Range,
    verified: Option<&[u8]>,
) -> Result<Option<Vec<u8>>> {
    let stem = range.stem();
    let mut found = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(suffix) = name
            .to_str()
            .and_then(|s| s.strip_prefix(&stem))
            .and_then(|s| s.strip_suffix(".pdf"))
        else {
            continue;
        };
        if !suffix.is_empty()
            && !suffix
                .strip_prefix('-')
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(raw) = read_original(&entry.path())? else {
            continue;
        };
        let check = if verified == Some(raw.as_slice()) {
            Ok(())
        } else {
            validate(&raw, account, Document::Multi(range), dir)
        };
        match check {
            Ok(()) => {
                ensure!(
                    found.as_ref().is_none_or(|other| other == &raw),
                    "Conflicting range originals"
                );
                found = Some(raw);
            }
            Err(e) if e.is::<std::io::Error>() => return Err(e),
            Err(_) => continue,
        }
    }
    Ok(found)
}

// Temp file and destination are on the same filesystem. A conflicting
// unrelated or damaged file is never replaced, even after a concurrent create.
pub(super) fn publish(dir: &Path, doc: Document, id: u32, raw: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(raw)?;
    tmp.as_file().sync_all()?;
    let stem = match doc {
        Document::Month(month) => format!("{}-fio-{id}", month.format("%Y-%m")),
        Document::Multi(range) => range.stem(),
    };
    for n in 0..100 {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let name = format!("{stem}{suffix}.pdf");
        match tmp.persist_noclobber(dir.join(name)) {
            Ok(_) => {
                File::open(dir)?.sync_all()?;
                return Ok(());
            }
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => tmp = e.file,
            Err(e) => return Err(e.error.into()),
        }
    }
    anyhow::bail!("No safe PDF destination available")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Detached,
    ByIdResponse,
}

pub(super) fn validate(raw: &[u8], account: &str, doc: Document, dir: &Path) -> Result<()> {
    inspect(raw, account, doc, dir).map(drop)
}

pub(super) fn inspect(raw: &[u8], account: &str, doc: Document, dir: &Path) -> Result<String> {
    check_pdf(raw, account, doc, dir, Origin::Detached)
}

// Only the exact by-id response or its receipt-checked recovery copy.
pub(super) fn validate_response(
    raw: &[u8],
    account: &str,
    doc: Document,
    dir: &Path,
) -> Result<String> {
    check_pdf(raw, account, doc, dir, Origin::ByIdResponse)
}

fn check_pdf(
    raw: &[u8],
    account: &str,
    doc: Document,
    dir: &Path,
    origin: Origin,
) -> Result<String> {
    ensure!(
        raw.starts_with(b"%PDF-") && raw.trim_ascii_end().ends_with(b"%%EOF"),
        "Malformed PDF"
    );
    // Parse the actual document, reject parser repairs and never expose its diagnostics.
    let mut input = tempfile::tempfile_in(dir)?;
    input.write_all(raw)?;
    input.rewind()?;
    let output = Command::new("/usr/bin/pdftotext")
        .env_clear()
        .args(["-layout", "-enc", "UTF-8", "-", "-"])
        .stdin(Stdio::from(input))
        .output()
        .context("Poppler pdftotext required")?;
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "Malformed PDF"
    );
    let text = std::str::from_utf8(&output.stdout)?;
    let header = text.split('\u{c}').next().unwrap_or_default();
    let account_re = Regex::new(
        r"(?im)^\s*(?:číslo účtu|účet|account(?: number)?)\s*:?\s*([0-9]{1,10})\s*/\s*2010\b",
    )?;
    let period_re = Regex::new(
        r"(?im)^\s*(?:období|výpis za období|za období|(?:statement )?period)\s*:?\s*(?:od\s+)?([0-9]{1,2}\.\s*[0-9]{1,2}\.\s*[0-9]{4}|[0-9]{4}-[0-9]{2}-[0-9]{2})\s*(?:-|–|—|až|do|to)\s*([0-9]{1,2}\.\s*[0-9]{1,2}\.\s*[0-9]{4}|[0-9]{4}-[0-9]{2}-[0-9]{2})\b",
    )?;
    let accounts: Vec<_> = account_re.captures_iter(header).collect();
    let dates: Vec<_> = period_re.captures_iter(header).collect();
    ensure!(
        accounts.len() == 1
            && accounts[0][1].trim_start_matches('0') == account.trim_start_matches('0'),
        "Unverified PDF account"
    );
    let parse = |s: &str| {
        Date::parse_from_str(&s.split_whitespace().collect::<String>(), "%d.%m.%Y")
            .or_else(|_| s.parse())
    };
    let (start, end) = match doc {
        Document::Month(month) => (month, (month + Months::new(1)).pred_opt().unwrap()),
        Document::Multi(range) => {
            check_identity(text, header, range, origin)?;
            (range.start, range.end)
        }
    };
    ensure!(
        dates.len() == 1 && parse(&dates[0][1])? == start && parse(&dates[0][2])? == end,
        "Unverified PDF period"
    );
    Ok(header.to_owned())
}

// Detect labels independently of parsing their values. A broken or repeated
// label anywhere in the document must never become "identity not printed".
fn check_identity(text: &str, header: &str, range: Range, origin: Origin) -> Result<()> {
    let label = r"(?:číslo[ \t]+výpisu|č\.?[ \t]+výpisu|výpis[ \t]+(?:číslo|č\.?|id)|statement[ \t]*(?:number|no\.?|id|#))";
    // Deliberately recognize more than the isolated formats we accept.
    let markers = Regex::new(
        r"(?i)\b(?:číslo\s+výpisu|č\.?\s*výpisu|výpis\s+(?:číslo|č\.?|id)|statement\s*(?:number|no\.?|id|#)|(?:výpis|statement)[ \t]*:?[ \t]*[0-9])",
    )?;
    let mut hits = markers.find_iter(text);
    let bare = Regex::new(r"(?m)^[\x0c \t]*[0-9]{1,4}[ \t]*/[ \t]*[0-9]{1,4}[ \t]*\r?$")?;
    ensure!(!bare.is_match(text), "Ambiguous PDF statement identity");
    if hits.next().is_none() {
        ensure!(
            origin == Origin::ByIdResponse,
            "Missing PDF statement identity"
        );
        return Ok(());
    }
    ensure!(hits.next().is_none(), "Repeated PDF statement identity");
    let identity = Regex::new(&format!(
        r"(?im)^[ \t]*{label}[ \t]*:?[ \t]*([0-9]{{1,4}})[ \t]*/[ \t]*([0-9]{{1,4}})[ \t]*\r?$"
    ))?;
    let id = identity
        .captures(header)
        .context("Malformed PDF statement identity")?;
    let (year, number) = if id[1].len() == 4 {
        (&id[1], &id[2])
    } else {
        (&id[2], &id[1])
    };
    ensure!(
        year.len() == 4
            && number.len() <= 3
            && year.parse::<i32>()? == range.year
            && number.parse::<u32>()? == range.number,
        "Unverified PDF statement identity"
    );
    Ok(())
}
