//! Only validated monthly originals count towards directory coverage.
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

pub(super) fn present(paths: &[PathBuf], account: &str, month: Date, dir: &Path) -> Result<bool> {
    for path in paths {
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
            continue;
        }
        let raw = bank::read_limited(f, 128 * 1024 * 1024)?;
        match validate(&raw, account, month, dir) {
            Ok(()) => return Ok(true),
            Err(e) if e.is::<std::io::Error>() => return Err(e),
            Err(_) => continue,
        }
    }
    Ok(false)
}

// Temp file and destination are on the same filesystem. A conflicting
// unrelated or damaged file is never replaced, even after a concurrent create.
pub(super) fn publish(dir: &Path, month: Date, id: u32, raw: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(raw)?;
    tmp.as_file().sync_all()?;
    for n in 0..100 {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let name = format!("{}-fio-{id}{suffix}.pdf", month.format("%Y-%m"));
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

pub(super) fn validate(raw: &[u8], account: &str, month: Date, dir: &Path) -> Result<()> {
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
    ensure!(
        dates.len() == 1
            && parse(&dates[0][1])? == month
            && parse(&dates[0][2])? == (month + Months::new(1)).pred_opt().unwrap(),
        "Unverified PDF period"
    );
    Ok(())
}
