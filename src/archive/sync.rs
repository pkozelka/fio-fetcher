use super::bank::{Request, Source, today};
use super::*;
use crate::client::api::FioRawTransaction;
use chrono::{Duration, Utc};
use rusqlite::OptionalExtension;
use serde_json::json;
use std::collections::BTreeMap;

#[derive(clap::Args)]
pub struct SyncArgs {
    #[command(flatten)]
    location: Location,
    #[command(flatten)]
    source: Source,
    #[arg(long)]
    from_date: Option<Date>,
    #[arg(long)]
    to_date: Option<Date>,
    /// Allow older windows after manual unlock.
    #[arg(long)]
    historical: bool,
    #[arg(long,default_value_t=7,value_parser=clap::value_parser!(u8).range(0..=90))]
    replay_days: u8,
    #[arg(long)]
    jsonl: bool,
}
type Window = (Date, Date);
fn plan(
    (start, end): Window,
    today: Date,
    covered: &[Window],
    historical: bool,
    replay: u8,
) -> Vec<Window> {
    let floor = if historical {
        start
    } else {
        start.max(today - Duration::days(89))
    };
    let mut wants: Vec<Window> = Vec::new();
    for day in floor.iter_days().take_while(|d| *d <= end.min(today)) {
        let recent = !historical && (today - day).num_days() < i64::from(replay);
        if !recent && covered.iter().any(|&(a, b)| a <= day && day <= b) {
            continue;
        }
        match wants.last_mut() {
            Some((a, b)) if b.succ_opt() == Some(day) && (day - *a).num_days() < 90 => *b = day,
            _ => wants.push((day, day)),
        }
    }
    wants
}
fn coverage(db: &Connection) -> Result<Vec<Window>> {
    let mut q = db.prepare("SELECT start,end FROM periods")?;
    Ok(q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn decode(
    account: &str,
    (a, b): Window,
    raw: &[u8],
) -> Result<BTreeMap<i64, (Date, Value)>> {
    let mut value: Value =
        serde_json::from_slice(raw).map_err(|_| anyhow::anyhow!("Invalid bank JSON"))?;
    let stmt = value
        .get_mut("accountStatement")
        .context("Missing statement")?;
    let info = &stmt["info"];
    verify_account(info, account)?;
    ensure!(
        bank_date(&info["dateStart"]) == Some(a) && bank_date(&info["dateEnd"]) == Some(b),
        "Unconfirmed bank period"
    );
    let list = stmt
        .get_mut("transactionList")
        .context("Missing transaction list")?;
    let mut records = BTreeMap::new();
    if !list.is_null() {
        for fields in list
            .get_mut("transaction")
            .and_then(Value::as_array_mut)
            .context("Invalid transaction list")?
        {
            let row = FioRawTransaction(fields.take());
            let t = row.to_transaction().context("Invalid movement")?;
            ensure!((a..=b).contains(&t.date), "Movement outside period");
            let event = json!({"id":t.id,"date":t.date,"amount":t.amount.to_string(),"currency":t.currency,"fields":row.0});
            ensure!(
                records.insert(t.id, (t.date, event)).is_none(),
                "Duplicate movement ID"
            );
        }
    }
    Ok(records)
}

fn store(db: &mut Connection, account: &str, (a, b): Window, raw: &[u8]) -> Result<()> {
    let records = decode(account, (a, b), raw)?;
    let tx = db.transaction()?;
    {
        let mut q = tx.prepare("SELECT id FROM transactions WHERE day BETWEEN ? AND ?")?;
        for id in q.query_map(params![a, b], |r| r.get::<_, i64>(0))? {
            ensure!(
                records.contains_key(&id?),
                "Previously archived ID missing; archive preserved"
            );
        }
    }
    for (&id, (day, event)) in &records {
        tx.prepare_cached("INSERT INTO transactions(id,day,json) VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET day=excluded.day,json=excluded.json")?.execute(params![id,day,event.to_string()])?;
        project_api(&tx, id, *day, event)?;
    }
    // Keep the previous exact payload when a replay changes a window.
    tx.execute(
        "INSERT INTO period_revisions(start,end,raw,observed_utc,count)
         SELECT start,end,raw,observed_utc,count FROM periods WHERE start=? AND end=? AND raw<>?",
        params![a, b, raw],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO periods(start,end,raw,observed_utc,count) VALUES(?,?,?,?,?)",
        params![a, b, raw, Utc::now().timestamp(), records.len()],
    )?;
    tx.commit()?;
    Ok(())
}

impl SyncArgs {
    pub fn run(self) -> Result<bool> {
        let resolved = self.location.resolve()?;
        let local = resolved.local;
        let source = self.source.resolved(resolved.token_file)?;
        let today = today()?;
        let end = self.to_date.unwrap_or(today);
        ensure!(
            end <= today && (!self.historical || self.from_date.is_some()),
            "Historical sync requires --from-date; future dates are invalid"
        );
        let mut archive = local.open(true)?;
        let db = &mut archive.db;
        let saved: Option<Date> = db
            .query_row(
                "SELECT value FROM state WHERE key='starting_date'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let start = self
            .from_date
            .or(saved)
            .unwrap_or(today - Duration::days(89));
        ensure!(
            (Date::from_ymd_opt(1990, 1, 1).unwrap()..=end).contains(&start),
            "Invalid requested range"
        );
        let wants = plan(
            (start, end),
            today,
            &coverage(db)?,
            self.historical,
            self.replay_days,
        );
        ensure!(
            !source.offline() || wants.len() <= 1,
            "Offline replay requires a single window"
        );
        if saved.is_none_or(|s| start < s) {
            db.execute(
                "INSERT OR REPLACE INTO state VALUES('starting_date',?)",
                [start],
            )?;
        }
        for (completed, &(a, b)) in wants.iter().enumerate() {
            let raw = match source.fetch(db, Request::Period(a, b), || Ok(())) {
                Err(e) if self.historical && bank::BankError::locked(&e) => {
                    println!(
                        "{}",
                        json!({"status":"waiting_for_unlock","http_status":422,
                        "completed_periods_this_run":completed,
                        "uncovered_periods":plan((start,end),today,&coverage(db)?,true,0)})
                    );
                    return Ok(false);
                }
                result => result?,
            };
            store(db, &local.account, (a, b), &raw)?;
        }
        if self.jsonl {
            local.export(db)?
        }
        let total: usize = db.query_row("SELECT count(*) FROM transactions", [], |r| r.get(0))?;
        let gaps = plan((start, end), today, &coverage(db)?, true, 0);
        println!(
            "{}",
            json!({"transactions_total":total,"completed_periods_this_run":wants.len(),"uncovered_periods":gaps})
        );
        Ok(gaps.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_replay_and_gaps() {
        let t: Date = "2026-12-10".parse().unwrap();
        let ago = |n| t - Duration::days(n);
        let range = (ago(100), t);
        assert_eq!(plan(range, t, &[], false, 7), [(ago(89), t)]);
        assert_eq!(plan(range, t, &[(ago(89), t)], false, 7), [(ago(6), t)]);
        assert_eq!(
            plan(range, t, &[(ago(89), t)], true, 7),
            [(ago(100), ago(90))]
        );
        assert_eq!(
            plan(range, t, &[(ago(7), t)], false, 0),
            [(ago(89), ago(8))]
        );
        assert_eq!(
            plan(range, t, &[], true, 0),
            [(ago(100), ago(11)), (ago(10), t)]
        );
    }
}

#[cfg(test)]
mod writes {
    use super::*;
    #[test]
    fn account_scope_and_atomic_failure() {
        let date: Date = "2026-03-04".parse().unwrap();
        let mut dbs = Vec::new();
        for account in ["123", "456"] {
            let mut db = Connection::open_in_memory().unwrap();
            migrate(&mut db, account).unwrap();
            let body = |amount: &str| {
                json!({"accountStatement":{"info":{"accountId":account,"bankId":"2010","dateStart":date,"dateEnd":date},"transactionList":{"transaction":[{"column22":{"value":7},"column1":{"value":amount},"column14":{"value":"EUR"},"column0":{"value":date}}]}}}).to_string()
            };
            let original = body("123.000");
            store(&mut db, account, (date, date), original.as_bytes()).unwrap();
            db.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON periods BEGIN SELECT RAISE(ABORT,'injected failure'); END;").unwrap();
            assert!(store(&mut db, account, (date, date), body("45.00").as_bytes()).is_err());
            assert_eq!(
                db.query_row("SELECT amount FROM transactions WHERE id=7", [], |r| r
                    .get::<_, String>(
                    0
                ))
                .unwrap(),
                "123.000"
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM period_revisions", [], |r| r
                    .get::<_, usize>(0))
                    .unwrap(),
                0
            );
            db.execute_batch("DROP TRIGGER fail").unwrap();
            store(&mut db, account, (date, date), body("45.00").as_bytes()).unwrap();
            assert_eq!(
                db.query_row("SELECT raw FROM period_revisions", [], |r| r
                    .get::<_, Vec<u8>>(0))
                    .unwrap(),
                original.as_bytes()
            );
            dbs.push(db);
        }
        assert!(migrate(&mut dbs[0], "456").is_err());
    }
}
