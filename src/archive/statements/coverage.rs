//! Read-only monthly evidence. Never turn missing transactions into missing PDFs.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(clap::Args)]
pub struct Coverage {
    #[command(flatten)]
    location: Location,
    /// First month of the report, inclusive (YYYY-MM).
    #[arg(long,value_parser=parse_month)]
    from_month: Date,
    #[arg(long)]
    pdf_dir: Option<PathBuf>,
}

fn table(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [name],
        |r| r.get(0),
    )?)
}

#[derive(Default)]
struct Activity {
    days: BTreeSet<Date>,
    movements: BTreeSet<Date>,
}
impl Activity {
    fn read(db: &Connection, account: &str) -> Result<Self> {
        let mut result = Self::default();
        let mut q = db.prepare("SELECT start,end,raw,count FROM periods")?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let (start, end): (Date, Date) = (row.get(0)?, row.get(1)?);
            ensure!(
                (0..90).contains(&(end - start).num_days()),
                "Invalid API window"
            );
            let records = sync::decode(account, (start, end), row.get_ref(2)?.as_blob()?)?;
            ensure!(
                records.len() == row.get::<_, usize>(3)?,
                "API count mismatch"
            );
            result
                .days
                .extend(start.iter_days().take_while(|d| *d <= end));
            result
                .movements
                .extend(records.values().map(|(day, _)| *day));
        }
        // Even unresolved rows veto a zero claim. They never fill a coverage gap.
        for name in ["transactions", "historical_movements", "csv_movements"] {
            if table(db, name)? {
                let mut q = db.prepare(&format!("SELECT DISTINCT day FROM {name}"))?;
                for day in q.query_map([], |r| r.get::<_, Date>(0))? {
                    result.movements.insert(day?);
                }
            }
        }
        Ok(result)
    }
}

#[derive(Default)]
struct Inventory {
    originals: BTreeMap<(Date, Date), String>,
    rejected: usize,
}
impl Inventory {
    fn add(&mut self, start: Date, end: Date, header: &str) -> Result<()> {
        ensure!(
            start.day() == 1 && start <= end && end.succ_opt().is_some_and(|d| d.day() == 1),
            "Invalid statement dates"
        );
        if let Some(old) = self.originals.insert((start, end), header.to_owned()) {
            ensure!(old == header, "Conflicting headers for one period");
        }
        Ok(())
    }
    fn read(db: &Connection, account: &str, dir: &Path) -> Result<Self> {
        let mut inv = Self::default();
        // Keep parser scratch space outside the archive, including legacy archives.
        let tmp = tempfile::tempdir()?;
        if table(db, "statement_ranges")? {
            ranges::visit(
                db,
                tmp.path(),
                account,
                "lastStatement+by-id",
                |range, _, header| inv.add(range.start, range.end, header),
            )?;
        }
        if table(db, "statements")? {
            let mut q = db.prepare("SELECT month,original FROM statements")?;
            let mut rows = q.query([])?;
            while let Some(row) = rows.next()? {
                let m: Date = row.get(0)?;
                let header = pdf::inspect(
                    row.get_ref(1)?.as_blob()?,
                    account,
                    Document::Month(m),
                    tmp.path(),
                )?;
                inv.add(m, last(m), &header)?;
            }
        }
        if dir.try_exists()? {
            reject_symlink_components(dir)?;
            let meta = dir.symlink_metadata()?;
            ensure!(meta.is_dir() && private(&meta), "Unsafe PDF directory");
            for (m, files) in pdf::inventory(dir)? {
                for file in files {
                    let Some(raw) = pdf::read_original(&file)? else {
                        inv.rejected += 1;
                        continue;
                    };
                    match pdf::inspect(&raw, account, Document::Month(m), tmp.path()) {
                        Ok(header) => inv.add(m, last(m), &header)?,
                        Err(e) if e.is::<std::io::Error>() => return Err(e),
                        Err(_) => inv.rejected += 1,
                    }
                }
            }
        }
        Ok(inv)
    }
}
fn last(m: Date) -> Date {
    (m + Months::new(1)).pred_opt().unwrap()
}

fn report(first: Date, day: Date, activity: &Activity, inventory: &Inventory) -> Value {
    let mut m = first;
    let mut months = vec![];
    while m < day.with_day(1).unwrap() {
        let end = last(m);
        let covered = activity.days.range(m..=end).count();
        let complete = covered == end.day() as usize;
        let observed = activity.movements.range(m..=end).next().is_some();
        let pdf = inventory.originals.keys().any(|&(a, b)| a <= m && end <= b);
        months.push(
            json!({"month":m.format("%Y-%m").to_string(),"pdf_covered":pdf,
            "api_days":covered,"api_complete":complete,
            "movements":if observed {"observed"} else if complete {"zero"} else {"unknown"}}),
        );
        m = m + Months::new(1);
    }
    json!({"months":months,"rejected_files":inventory.rejected,"current_month_excluded":true})
}

impl Coverage {
    pub fn run(self) -> Result<()> {
        let resolved = self.location.resolve()?;
        let local = resolved.local;
        let dir = self
            .pdf_dir
            .or(resolved.pdf_dir)
            .unwrap_or_else(|| local.data_dir.join(&local.account));
        let mut db = local.read_only()?;
        let tx = db.transaction()?;
        let stored: String = tx
            .query_row(
                "SELECT value FROM state WHERE key='archive_account'",
                [],
                |r| r.get(0),
            )
            .context("Coverage requires a bound archive")?;
        ensure!(
            stored == local.account
                && tx.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 1,
            "Unexpected archive identity or version"
        );
        let activity = Activity::read(&tx, &local.account)?;
        let inventory = Inventory::read(&tx, &local.account, &dir)?;
        println!(
            "{}",
            report(self.from_month, today()?, &activity, &inventory)
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn date(s: &str) -> Date {
        s.parse().unwrap()
    }

    #[test]
    fn only_a_complete_closed_month_proves_zero_and_never_rules_out_a_pdf() {
        let mut a = Activity::default();
        let start = date("2024-02-01");
        let day = date("2024-03-12");
        let gap = date("2024-02-17");
        a.days.extend(
            start
                .iter_days()
                .take_while(|d| *d <= day)
                .filter(|d| *d != gap),
        );
        let inventory = Inventory::default();
        let row = |a: &Activity| {
            let r = report(start, day, a, &inventory);
            assert_eq!(r["months"].as_array().unwrap().len(), 1);
            assert_eq!(r["months"][0]["pdf_covered"], false);
            r["months"][0].clone()
        };
        assert_eq!(row(&a)["movements"], "unknown");
        a.days.insert(gap);
        assert_eq!(row(&a)["movements"], "zero");
        a.movements.insert(gap);
        assert_eq!(row(&a)["movements"], "observed");
    }
}
