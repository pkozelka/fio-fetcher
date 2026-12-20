//! Verified latest ranges are independent originals, never monthly coverage.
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

pub(super) fn save(db: &Connection, range: Range, bytes: &[u8]) -> Result<()> {
    let n = db.execute(
        "UPDATE statement_ranges SET original=? WHERE start=? AND end=?
        AND year=? AND number=? AND original IS NULL",
        params![bytes, range.start, range.end, range.year, range.number],
    )?;
    ensure!(n == 1, "Cannot replace saved original");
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
pub(super) fn recover(db: &Connection, dir: &Path, account: &str, source: &str) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT start,end,year,number,original FROM statement_ranges
        WHERE source=? AND original IS NOT NULL",
    )?;
    let mut rows = stmt.query([source])?;
    while let Some(r) = rows.next()? {
        let (start, end, k) = row(r)?;
        let range = checked(start, end, k)?;
        let raw = r.get_ref(4)?.as_blob()?;
        if let Some(file) = pdf::range_file(dir, account, range)? {
            ensure!(file == raw, "Saved range and archive file disagree");
        } else {
            pdf::validate(raw, account, Document::Multi(range), dir)
                .context("Cannot verify saved range original; repair required")?;
            pdf::publish(dir, Document::Multi(range), k.id, raw)?;
        }
        reconcile(db, range)?;
    }
    Ok(())
}
