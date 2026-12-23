//! Each revalidated original covers its complete months without splitting the PDF.
use super::*;
use pdf::Range;

pub(super) fn checked(start: Date, end: Date, k: Key) -> Result<Range> {
    ensure!(
        (1990..=9999).contains(&start.year())
            && (1990..=9999).contains(&end.year())
            && start.day() == 1
            && end >= start + Months::new(1)
            && end < start + Months::new(12)
            && end.succ_opt().is_some_and(|d| d.day() == 1)
            && (start.year()..=end.year()).contains(&k.year)
            && (1990..=9999).contains(&k.year)
            && (1..=999).contains(&k.id),
        "Expected two to twelve complete calendar months"
    );
    Ok(Range {
        start,
        end,
        year: k.year,
        number: k.id,
    })
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Date, Date, Key)> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        Key {
            year: r.get(2)?,
            id: r.get(3)?,
        },
    ))
}

pub(super) fn observed(db: &Connection, day: Date, source: &str) -> Result<Option<Range>> {
    db.query_row(
        "SELECT start,end,year,number FROM statement_ranges
        WHERE observed_day=? AND source=?",
        params![day, source],
        row,
    )
    .optional()?
    .map(|(start, end, k)| checked(start, end, k))
    .transpose()
}

pub(super) fn observe(db: &Connection, range: Range, day: Date, source: &str) -> Result<()> {
    ensure!(
        range.end < day.with_day(1).unwrap(),
        "Latest range has not closed"
    );
    let monthly: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM statements WHERE substr(month,1,4)=? AND number=?
         UNION ALL SELECT 1 FROM statement_metadata WHERE year=? AND number=?)",
        params![
            range.year.to_string(),
            range.number,
            range.year,
            range.number
        ],
        |r| r.get(0),
    )?;
    ensure!(
        !monthly,
        "Range identity already bound to monthly statement"
    );
    let changed = db.execute(
        "INSERT INTO statement_ranges(start,end,year,number,observed_day,source)
         VALUES(?,?,?,?,?,?) ON CONFLICT(year,number) DO UPDATE SET observed_day=excluded.observed_day
         WHERE start=excluded.start AND end=excluded.end AND source=excluded.source",
        params![range.start, range.end, range.year, range.number, day, source])?;
    ensure!(changed == 1, "Conflicting range identity");
    Ok(())
}

pub(super) fn present(db: &Connection, dir: &Path, account: &str, range: Range) -> Result<bool> {
    // recover already authenticated every saved original under the writer lock.
    let saved: bool = db.query_row(
        "SELECT original IS NOT NULL FROM statement_ranges WHERE year=? AND number=?",
        params![range.year, range.number],
        |r| r.get(0),
    )?;
    if saved {
        return Ok(true);
    }
    let Some(raw) = pdf::range_file(dir, account, range)? else {
        return Ok(false);
    };
    save(db, range, &raw)?;
    reconcile(db, range)?;
    Ok(true)
}

fn save(db: &Connection, range: Range, bytes: &[u8]) -> Result<()> {
    let n = db.execute(
        "UPDATE statement_ranges SET original=? WHERE start=? AND end=?
        AND year=? AND number=? AND original IS NULL",
        params![bytes, range.start, range.end, range.year, range.number],
    )?;
    ensure!(n == 1, "Cannot replace saved original");
    Ok(())
}

// A metadata observation alone says nothing about the origin of a file.
// Bind the exact response to this account, environment and official range.
// The private database is the trust boundary, the digest detects corruption.
fn receipt(account: &str, source: &str, range: Range, raw: &[u8]) -> ring::digest::Digest {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(format!("fio:by-id:pdf:v1/{source}/{account}/2010/{}/", range.stem()).as_bytes());
    hash.update(raw);
    hash.finish()
}

pub(super) fn save_response(
    db: &mut Connection,
    account: &str,
    source: &str,
    day: Date,
    range: Range,
    raw: &[u8],
) -> Result<()> {
    let tx = db.transaction()?;
    ensure!(
        observed(&tx, day, source)? == Some(range),
        "Missing matching by-id observation"
    );
    save(&tx, range, raw)?;
    tx.execute(
        "INSERT INTO statement_range_receipts(year,number,source,sha256) VALUES(?,?,?,?)",
        params![
            range.year,
            range.number,
            source,
            receipt(account, source, range, raw).as_ref()
        ],
    )?;
    tx.commit()?;
    Ok(())
}

pub(super) fn reconcile(db: &Connection, range: Range) -> Result<()> {
    db.execute(
        "UPDATE statement_attempts SET outcome='archived' WHERE month=? AND outcome='pending'",
        [range.stem()],
    )?;
    Ok(())
}

// Recover interrupted publications even if lastStatement has since moved on.
// Validate one original at a time and never overwrite an occupied path.
pub(super) fn recover(
    db: &Connection,
    dir: &Path,
    account: &str,
    source: &str,
) -> Result<Vec<Range>> {
    let mut verified = Vec::new();
    visit(db, dir, account, source, |range, raw, _| {
        pdf::publish_range(dir, account, range, raw)?;
        reconcile(db, range)?;
        verified.push(range);
        Ok(())
    })?;
    Ok(verified)
}

// Only visit bytes that passed both provenance and PDF validation.
pub(super) fn visit(
    db: &Connection,
    dir: &Path,
    account: &str,
    source: &str,
    mut visitor: impl FnMut(Range, &[u8], &str) -> Result<()>,
) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT r.start,r.end,r.year,r.number,r.original,p.source,p.sha256
         FROM statement_ranges r LEFT JOIN statement_range_receipts p USING(year,number)
         WHERE r.source=? AND (r.original IS NOT NULL OR p.sha256 IS NOT NULL)",
    )?;
    let mut rows = stmt.query([source])?;
    while let Some(r) = rows.next()? {
        let (start, end, k) = row(r)?;
        let range = checked(start, end, k)?;
        let raw = r.get_ref(4)?.as_blob()?;
        let doc = Document::Multi(range);
        let header = if let Some(saved_source) = r.get::<_, Option<String>>(5)? {
            ensure!(
                saved_source == source
                    && r.get_ref(6)?.as_blob()? == receipt(account, source, range, raw).as_ref(),
                "Saved by-id response failed integrity check"
            );
            pdf::validate_response(raw, account, doc, dir)?
        } else {
            // Legacy and locally adopted originals must still prove printed identity.
            pdf::inspect(raw, account, doc, dir)?
        };
        visitor(range, raw, &header)?;
    }
    Ok(())
}
