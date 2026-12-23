use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};
fn home() -> tempfile::TempDir {
    let h = tempfile::tempdir().unwrap();
    private(h.path(), 0o700);
    h
}
fn private(p: &Path, mode: u32) {
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap()
}
fn run(h: &Path, cmd: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fio-fetcher"))
        .env_clear()
        .env("HOME", h)
        .arg(cmd)
        .args(["--account", "123", "--data-dir"])
        .arg(h)
        .args(args)
        .output()
        .unwrap()
}
fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}
#[test]
fn migrate_rollback_retry_export_and_lock() {
    let h = home();
    let dir = h.path();
    let path = dir.join("123.sqlite");
    let db = Connection::open(&path).unwrap();
    private(&path, 0o600);
    db.execute_batch("CREATE TABLE transactions(id INTEGER PRIMARY KEY,day TEXT NOT NULL,json TEXT NOT NULL);
 CREATE TABLE csv_movements(source_sha256 TEXT,source_row INTEGER,day TEXT,amount TEXT,currency TEXT,fields_json TEXT,PRIMARY KEY(source_sha256,source_row));
 INSERT INTO csv_movements VALUES('file',1,'2024-01-01','1.00','CZK','{\"VS\":\"001\"}');
 INSERT INTO transactions VALUES(2,'2024-01-01','broken');").unwrap();
    let event = r#"{"id":1,"date":"2024-01-01","currency":"BAD","fields":{"column1":{"value":9007199254740993.030},"column14":{"value":"EUR"},"column22":{"value":1},"column2":{"value":"00001"},"column3":{"value":"0100"},"column10":{"value":"Name"},"column5":{"value":"0004"},"column6":{"value":"005"},"column16":{"value":"msg"},"column25":{"value":"note"}}}"#;
    db.execute("INSERT INTO transactions VALUES(1,'2024-01-01',?)", [event])
        .unwrap();
    assert!(!run(dir, "migrate", &[]).status.success());
    assert!(db.prepare("SELECT amount FROM transactions").is_err());
    db.execute(
        "UPDATE transactions SET json=? WHERE id=2",
        [r#"{"id":2,"currency":"CZK","fields":{"column2":{"value":"CZK"}}}"#],
    )
    .unwrap();
    for _ in 0..2 {
        ok(run(dir, "migrate", &[]));
    }
    assert_eq!(
        db.query_row("SELECT json FROM transactions WHERE id=1", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        event
    );
    db.query_row("SELECT 1 FROM transactions WHERE amount='9007199254740993.030' AND currency='EUR' AND vs='0004' AND ss='005' AND bank_code='0100' AND counter_account='00001' AND counter_account_name='Name' AND message='msg' AND comment='note' AND booking_date=day",[],|_|Ok(())).unwrap();
    db.query_row(
        "SELECT 1 FROM transactions WHERE id=2 AND currency IS NULL AND amount IS NULL",
        [],
        |_| Ok(()),
    )
    .unwrap();
    db.query_row("SELECT 1 FROM csv_movements WHERE vs='001'", [], |_| Ok(()))
        .unwrap();
    ok(run(dir, "export-jsonl", &[]));
    let path = dir.join("123.jsonl");
    let contents = fs::read_to_string(&path).unwrap();
    assert_eq!(contents.lines().count(), 2);
    assert!(contents.contains(r#""amount":"9007199254740993.030""#));
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
    let lock = fs::File::open(dir.join("123.lock")).unwrap();
    lock.lock().unwrap();
    assert!(!run(dir, "export-jsonl", &[]).status.success());
    assert_eq!(fs::read_to_string(path).unwrap(), contents);
}

#[test]
fn csv_import() {
    let h = home();
    let dir = h.path();
    let path = dir.join("Pohyby_na_uctu-123_20260101-20261231.csv");
    let import = |p: &Path| {
        run(
            dir,
            "import-csv",
            &["--csv", p.to_str().unwrap(), "--label", "Synthetic"],
        )
    };
    fs::write(&path, "Datum;Objem;Měna\n1.2.2026;xyz;CZK").unwrap();
    private(&path, 0o600);
    assert!(!import(&path).status.success());
    let other = dir.join("Pohyby_na_uctu-999_20260101-20261231.csv");
    let row = "1. 2. 2026;-1 234,560;CZK;001;002;žluťoučký;other\n";
    fs::write(
        &path,
        format!("\u{feff}Datum;Objem;Měna;VS;SS;Zpráva pro příjemce;Komentář\n{row}{row}"),
    )
    .unwrap();
    fs::copy(&path, &other).unwrap();
    assert!(!import(&other).status.success());
    assert!(!dir.join("123.sqlite").exists());
    for n in [2, 0] {
        let result: serde_json::Value = serde_json::from_str(&ok(import(&path))).unwrap();
        assert_eq!(result["inserted"], n);
    }
    let db = Connection::open(dir.join("123.sqlite")).unwrap();
    assert_eq!(db.query_row("SELECT count(*) FROM csv_movements WHERE amount='-1234.560' AND vs='001' AND ss='002' AND message='žluťoučký' AND comment='other' AND booking_date='2026-02-01'",[],|r|r.get::<_,usize>(0)).unwrap(),2);
    assert_eq!(
        db.query_row("SELECT raw FROM csv_originals", [], |r| r
            .get::<_, Vec<u8>>(0))
            .unwrap(),
        fs::read(path).unwrap()
    );
    for table in ["transactions", "periods"] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            0
        );
    }
}

#[test]
fn sync_replay() {
    use serde_json::json;
    let h = home();
    let dir = h.path();
    let path = dir.join("response.json");
    let d = chrono::Utc::now().date_naive() - chrono::Duration::days(2);
    let date = d.to_string();
    let invoke = |replay: &str| {
        run(
            dir,
            "sync",
            &[
                "--response-file",
                path.to_str().unwrap(),
                "--from-date",
                &date,
                "--to-date",
                &date,
                "--replay-days",
                replay,
                "--jsonl",
            ],
        )
    };
    let item = |id: i64| json!({"column22":{"value":id},"column17":{"value":"777"},"column0":{"value":format!("{d}+0100")},"column14":{"value":"CZK"},"column2":{"value":"00009"},"column1":{"value":"-17.030"},"column5":{"value":"001"}});
    let payload = |rows: serde_json::Value| json!({"accountStatement":{"info":{"accountId":"00123","bankId":2010,"dateStart":format!("{d}+01:00"),"dateEnd":date},"transactionList":rows}});
    fs::write(&path, payload(serde_json::Value::Null).to_string()).unwrap();
    ok(invoke("7"));
    fs::write(&path, "malformed").unwrap();
    assert!(ok(invoke("0")).contains(r#""completed_periods_this_run":0"#));
    assert!(!invoke("7").status.success());
    let good = payload(json!({"transaction":[item(1),item(2)]}));
    let raw = serde_json::to_string_pretty(&good).unwrap();
    fs::write(&path, &raw).unwrap();
    for _ in 0..2 {
        assert!(ok(invoke("7")).contains(r#""transactions_total":2"#));
    }
    let mut wrong = good.clone();
    wrong["accountStatement"]["info"]["accountId"] = json!("987");
    let mut clipped = good.clone();
    clipped["accountStatement"]["info"]["dateStart"] = json!("2001-01-01");
    let mut bad = good.clone();
    bad["accountStatement"]["transactionList"]["transaction"][0]["column14"] = json!(null);
    for invalid in [
        wrong,
        clipped,
        bad,
        payload(json!({"transaction":[item(1),item(1)]})),
        payload(json!(null)),
    ] {
        fs::write(&path, invalid.to_string()).unwrap();
        assert!(!invoke("7").status.success());
    }
    let db = Connection::open(dir.join("123.sqlite")).unwrap();
    assert_eq!(
        db.query_row("SELECT raw FROM periods", [], |r| r.get::<_, Vec<u8>>(0))
            .unwrap(),
        raw.as_bytes()
    );
    assert_eq!(db.query_row("SELECT count(*) FROM transactions WHERE amount='-17.030' AND currency='CZK' AND instruction_id='777' AND vs='001' AND counter_account='00009'",[],|r|r.get::<_,usize>(0)).unwrap(),2);
    let export = fs::read_to_string(dir.join("123.jsonl")).unwrap();
    assert_eq!(export.lines().count(), 2);
    assert!(export.contains(r#""amount":"-17.030""#));
    let old = (d - chrono::Duration::days(110)).to_string();
    let output = run(
        dir,
        "sync",
        &[
            "--response-file",
            path.to_str().unwrap(),
            "--from-date",
            &old,
            "--to-date",
            &old,
        ],
    );
    assert_eq!(output.status.code(), Some(4));
}

#[test]
fn legacy_account_check_and_redacted_failure() {
    let h = home();
    let dir = h.path();
    let path = dir.join("123.sqlite");
    let db = Connection::open(&path).unwrap();
    private(&path, 0o600);
    db.execute_batch("CREATE TABLE periods(start TEXT,end TEXT,raw BLOB,observed_utc INTEGER,count INTEGER,PRIMARY KEY(start,end));").unwrap();
    let payload = |account: &str| {
        serde_json::json!({"accountStatement":{"info":{"accountId":account,"bankId":"2010"},"transactionList":null}}).to_string().into_bytes()
    };
    db.execute(
        "INSERT INTO periods VALUES('2023-12-01','2023-12-31',?,1,0)",
        [payload("456")],
    )
    .unwrap();
    assert!(!run(dir, "migrate", &[]).status.success());
    assert!(db.prepare("SELECT value FROM state").is_err());
    db.execute("UPDATE periods SET raw=?", [payload("00123")])
        .unwrap();
    ok(run(dir, "migrate", &[]));
    assert_eq!(
        db.query_row("SELECT raw FROM periods", [], |r| r.get::<_, Vec<u8>>(0))
            .unwrap(),
        payload("00123")
    );
    db.execute_batch("CREATE TRIGGER reject BEFORE INSERT ON state BEGIN SELECT RAISE(ABORT,'synthetic-private-diagnostic'); END;").unwrap();
    let failure = run(dir, "migrate", &["-vv"]);
    assert!(!failure.status.success());
    for bytes in [failure.stdout, failure.stderr] {
        assert!(!String::from_utf8_lossy(&bytes).contains("synthetic-private-diagnostic"));
    }
}

mod statements {
    use super::*;
    // Minimal one-page synthetic statement with a real cross-reference table.
    fn pdf(account: &str, period: &str) -> Vec<u8> {
        statement_pdf(account, period, "")
    }
    fn statement_pdf(account: &str, period: &str, identity: &str) -> Vec<u8> {
        page(&format!(
            "Account: {account}/2010\nPeriod: {period}\n{identity}"
        ))
    }
    fn fio_page(account: &str, period: &str, identity: &str) -> Vec<u8> {
        page(&format!(
            "Výpis z účtu\nÚčet: {account}\nVýpis za období: {period}\n{identity}"
        ))
    }
    fn page(lines: &str) -> Vec<u8> {
        use std::fmt::Write;
        // WinAnsi with an extra ccaron for synthetic Czech headers.
        let text = lines
            .replace('ý', r"\375")
            .replace('ú', r"\372")
            .replace('Ú', r"\332")
            .replace('č', r"\200")
            .replace('í', r"\355")
            .replace('\n', ") Tj 0 -18 Td (");
        let stream = format!("BT /F1 12 Tf 50 750 Td ({text}) Tj ET\n");
        let mut document = String::from("%PDF-1.4\n");
        let mut xref = String::from("xref\n0 6\n0000000000 65535 f \n");
        for (n,obj) in [
 "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
 "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
 "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".into(),
 "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding << /BaseEncoding /WinAnsiEncoding /Differences [128 /ccaron] >> >>".into(),
 format!("<< /Length {} >>\nstream\n{stream}endstream",stream.len())
 ].iter().enumerate(){
 writeln!(xref,"{:010} 00000 n ",document.len()).unwrap();
 writeln!(document,"{} 0 obj\n{}\nendobj",n+1,obj).unwrap();
 }
        let offset = document.len();
        writeln!(
            document,
            "{xref}trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{offset}\n%%EOF"
        )
        .unwrap();
        document.into_bytes()
    }
    fn replay(dir: &Path, day: &str, first: &str, extra: &[&str]) -> Output {
        let mut args = vec![
            "--as-of",
            day,
            "--from-month",
            first,
            "--response-file",
            dir.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        run(dir, "statements", &args)
    }
    // Local originals must not inherit group write access from a permissive umask.
    fn write_local_pdf(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> std::io::Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
            .write_all(data.as_ref())
    }
    fn account_dir(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("123");
        fs::create_dir(&path).unwrap();
        private(&path, 0o700);
        path
    }
    fn metadata(dir: &Path, number: u32, start: &str, end: &str) {
        let year = start[..4].parse::<i32>().unwrap();
        fs::write(
            dir.join("lastStatement"),
            serde_json::json!({"yearList":year,"idList":number}).to_string(),
        )
        .unwrap();
        let body = serde_json::json!({"accountStatement":{"info":{"bankId":"2010","accountId":"00123","yearList":year,"idList":number,"dateStart":start,"dateEnd":end},"transactionList":null}});
        fs::write(dir.join(format!("{year}-{number}.json")), body.to_string()).unwrap();
    }
    fn count(dir: &Path, table: &str) -> usize {
        let db = Connection::open(dir.join("123.sqlite")).unwrap();
        db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }
    const MULTI: &[&str] = &["--multi-month"];
    const FIVE: &str = "2024-01-01 - 2024-05-31";
    const NAME: &str = "range-2024-01-01_2024-05-31_fio-2024-17.pdf";
    pub(super) fn five(dir: &Path) -> Vec<u8> {
        metadata(dir, 17, "2024-01-01", "2024-05-31");
        fs::write(dir.join("lastStatement"), "017/2024").unwrap();
        let raw = statement_pdf("123", FIVE, "Statement number: 017/2024");
        fs::write(dir.join("2024-17.pdf"), &raw).unwrap();
        raw
    }

    #[test]
    fn locked_metadata_waits_for_explicit_retry_without_spending_pdf_attempt() {
        let h = home();
        let dir = h.path();
        metadata(dir, 2, "2024-02-01", "2024-02-29");
        fs::write(dir.join("2024-2.json"), "HTTP 422").unwrap();
        let invoke = |day: &str, flags: &[&str]| -> serde_json::Value {
            serde_json::from_str(&ok(replay(dir, day, "2024-02", flags))).unwrap()
        };
        let wait = invoke("2024-03-03", &[]);
        assert_eq!(wait["status"], "waiting_for_unlock");
        assert_eq!(wait["cached"], false);
        fs::remove_file(dir.join("2024-2.json")).unwrap();
        assert_eq!(invoke("2024-03-04", &[])["cached"], true);
        assert_eq!(count(dir, "statement_attempts"), 0);
        assert_eq!(count(dir, "statement_unavailable"), 0);
        metadata(dir, 2, "2024-02-01", "2024-02-29");
        assert_eq!(
            invoke("2024-03-04", &["--retry-locked", "--metadata-only"])["status"],
            "verified"
        );
        assert_eq!(count(dir, "statement_locks"), 0);
    }

    #[test]
    fn locked_pdf_keeps_daily_cap_but_does_not_block_a_newer_issue() {
        let h = home();
        let dir = h.path();
        metadata(dir, 2, "2024-02-01", "2024-02-29");
        fs::write(dir.join("2024-2.pdf"), "HTTP 422").unwrap();
        let invoke = |day: &str, flags: &[&str]| -> serde_json::Value {
            serde_json::from_str(&ok(replay(dir, day, "2024-02", flags))).unwrap()
        };
        let wait = invoke("2024-03-03", &[]);
        assert_eq!(wait["attempted"], true);
        assert_eq!(wait["status"], "waiting_for_unlock");
        assert_eq!(
            invoke("2024-03-03", &["--retry-locked"])["status"],
            "daily_limit"
        );
        fs::remove_file(dir.join("2024-2.pdf")).unwrap();
        assert_eq!(invoke("2024-03-04", &[])["cached"], true);
        assert_eq!(count(dir, "statement_attempts"), 1);
        metadata(dir, 3, "2024-03-01", "2024-03-31");
        fs::write(
            dir.join("2024-3.pdf"),
            pdf("123", "2024-03-01 - 2024-03-31"),
        )
        .unwrap();
        assert_eq!(invoke("2024-04-03", &[])["archived"], "2024-03-01");
        assert_eq!(count(dir, "statement_unavailable"), 0);
        fs::write(
            dir.join("2024-2.pdf"),
            pdf("123", "2024-02-01 - 2024-02-29"),
        )
        .unwrap();
        assert_eq!(
            invoke("2024-04-04", &["--retry-locked"])["archived"],
            "2024-02-01"
        );
        assert_eq!(count(dir, "statement_locks"), 0);
    }

    #[test]
    fn unchanged_locked_range_skips_by_id_until_unlocked() {
        let h = home();
        let dir = h.path();
        five(dir);
        fs::write(dir.join("2024-17.pdf"), "HTTP 422").unwrap();
        let invoke = |day: &str, flags: &[&str]| ok(replay(dir, day, "2024-01", flags));
        assert!(invoke("2024-06-03", MULTI).contains("waiting_for_unlock"));
        fs::remove_file(dir.join("2024-17.json")).unwrap();
        fs::remove_file(dir.join("2024-17.pdf")).unwrap();
        let wait: serde_json::Value = serde_json::from_str(&invoke("2024-06-04", MULTI)).unwrap();
        assert_eq!(wait["request"], "pdf");
        assert_eq!(wait["cached"], true);
        assert_eq!(count(dir, "statement_attempts"), 1);
        five(dir);
        assert!(invoke("2024-06-04", &["--multi-month", "--retry-locked"]).contains("archived"));
        assert_eq!(count(dir, "statement_locks"), 0);
        assert_eq!(count(dir, "statement_unavailable"), 0);
    }

    #[test]
    fn locked_latest_is_probed_again_next_day() {
        let h = home();
        let dir = h.path();
        fs::write(dir.join("lastStatement"), "HTTP 422").unwrap();
        assert!(ok(replay(dir, "2024-03-03", "2024-02", &[])).contains("waiting_for_unlock"));
        fs::remove_file(dir.join("lastStatement")).unwrap();
        assert!(ok(replay(dir, "2024-03-03", "2024-02", &[])).contains("waiting_for_unlock"));
        metadata(dir, 2, "2024-02-01", "2024-02-29");
        assert!(
            ok(replay(dir, "2024-03-04", "2024-02", &["--metadata-only"])).contains("verified")
        );
        assert_eq!(count(dir, "statement_locks"), 0);
    }

    #[test]
    fn range_opt_in_and_mixed_monthly_archive() {
        let h = home();
        let dir = h.path();
        let files = account_dir(dir);
        let jan = pdf("123", "2024-01-01 - 2024-01-31");
        write_local_pdf(files.join("2024-01-existing.pdf"), &jan).unwrap();
        let raw = five(dir);
        let invoke = |day: &str, flags: &[&str]| replay(dir, day, "2024-01", flags);
        assert!(!invoke("2024-06-03", &[]).status.success());
        assert_eq!(count(dir, "statement_ranges"), 0);
        let meta = ok(invoke("2024-06-03", &["--multi-month", "--metadata-only"]));
        assert!(meta.contains("verified") && meta.contains("2024-05-31"));
        assert_eq!(count(dir, "statement_attempts"), 0);
        fs::remove_file(dir.join("lastStatement")).unwrap();
        fs::remove_file(dir.join("2024-17.json")).unwrap();
        assert!(ok(invoke("2024-06-03", MULTI)).contains("archived"));
        fs::remove_file(dir.join("2024-17.pdf")).unwrap();
        assert!(ok(invoke("2024-06-03", MULTI)).contains("daily_limit"));
        assert!(ok(invoke("2024-06-03", &[])).contains("covered"));
        assert_eq!(fs::read(files.join(NAME)).unwrap(), raw);
        assert_eq!(fs::read_dir(&files).unwrap().count(), 2);
        for table in [
            "statements",
            "statement_metadata",
            "statement_latest",
            "statement_unavailable",
        ] {
            assert_eq!(count(dir, table), 0);
        }
        // A revalidated range covers May even without a monthly file.
        assert!(ok(invoke("2024-06-04", &[])).contains("covered"));
        assert_eq!(count(dir, "statement_attempts"), 1);
        // The next newly eligible month still has priority.
        metadata(dir, 9, "2024-06-01", "2024-06-30");
        let june = pdf("123", "2024-06-01 - 2024-06-30");
        fs::write(dir.join("2024-9.pdf"), &june).unwrap();
        assert!(ok(invoke("2024-07-03", MULTI)).contains("archived"));
        assert_eq!(fs::read(files.join("2024-06-fio-9.pdf")).unwrap(), june);
        assert_eq!(fs::read(files.join("2024-01-existing.pdf")).unwrap(), jan);
        assert_eq!(fs::read(files.join(NAME)).unwrap(), raw);
        assert_eq!(count(dir, "statement_attempts"), 2);
    }

    #[test]
    fn annual_range_recheck_and_filesystem_only_replay() {
        let h = home();
        let dir = h.path();
        let raw = statement_pdf("123", "2022-01-01 - 2022-12-31", "Statement no. 2022/4");
        let name = "range-2022-01-01_2022-12-31_fio-2022-4.pdf";
        let invoke = |dir: &Path, day: &str| replay(dir, day, "2022-01", MULTI);
        metadata(dir, 4, "2022-01-01", "2022-12-31");
        fs::write(dir.join("2022-4.pdf"), &raw).unwrap();
        assert!(ok(invoke(dir, "2025-03-03")).contains("archived"));
        fs::remove_file(dir.join("2022-4.pdf")).unwrap();
        fs::remove_file(dir.join("2022-4.json")).unwrap();
        assert!(ok(invoke(dir, "2025-03-04")).contains("range_present"));
        fs::remove_file(dir.join("lastStatement")).unwrap();
        assert!(ok(invoke(dir, "2025-03-04")).contains("range_present"));
        assert!(!invoke(dir, "2025-03-05").status.success());
        assert_eq!(count(dir, "statement_attempts"), 1);
        assert_eq!(count(dir, "statement_unavailable"), 0);
        assert_eq!(fs::read(dir.join("123").join(name)).unwrap(), raw);
        let other = home();
        let dir = other.path();
        write_local_pdf(account_dir(dir).join(name), &raw).unwrap();
        metadata(dir, 4, "2022-01-01", "2022-12-31");
        assert!(ok(invoke(dir, "2025-03-03")).contains("range_present"));
        assert_eq!(count(dir, "statement_range_receipts"), 0);
        fs::remove_file(dir.join("123").join(name)).unwrap();
        assert!(ok(invoke(dir, "2025-03-03")).contains("range_present"));
        assert_eq!(fs::read(dir.join("123").join(name)).unwrap(), raw);
        assert_eq!(count(dir, "statement_attempts"), 0);
        assert_eq!(fs::read_dir(dir.join("123")).unwrap().count(), 1);
    }

    #[test]
    fn range_recovery_preserves_tampered_paths_and_pending_attempt() {
        let h = home();
        let dir = h.path();
        let raw = five(dir);
        let invoke = || replay(dir, "2024-06-03", "2024-01", MULTI);
        ok(invoke());
        let target = dir.join("123").join(NAME);
        fs::remove_file(&target).unwrap();
        for f in ["lastStatement", "2024-17.json", "2024-17.pdf"] {
            fs::remove_file(dir.join(f)).unwrap();
        }
        let db = Connection::open(dir.join("123.sqlite")).unwrap();
        db.execute("UPDATE statement_attempts SET outcome='pending'", [])
            .unwrap();
        ok(invoke());
        assert_eq!(fs::read(&target).unwrap(), raw);
        db.query_row(
            "SELECT 1 FROM statement_attempts WHERE outcome='archived'",
            [],
            |_| Ok(()),
        )
        .unwrap();
        fs::write(&target, b"damaged").unwrap();
        ok(invoke());
        ok(invoke());
        assert_eq!(fs::read(&target).unwrap(), b"damaged");
        assert_eq!(
            fs::read(target.with_file_name(NAME.replace(".pdf", "-1.pdf"))).unwrap(),
            raw
        );
        assert_eq!(fs::read_dir(dir.join("123")).unwrap().count(), 2);
        db.execute("UPDATE statement_ranges SET original=x'00'", [])
            .unwrap();
        assert!(!invoke().status.success());
        assert_eq!(count(dir, "statement_attempts"), 1);
    }

    #[test]
    fn range_cutoff_and_invalid_metadata() {
        let h = home();
        let dir = h.path();
        five(dir);
        let invoke = |day: &str| replay(dir, day, "2024-01", MULTI);
        // The only available by-id file is for a different year. A future
        // latest year must stop before any by-id access.
        fs::write(dir.join("lastStatement"), "2025/17").unwrap();
        for day in ["2024-06-03", "2025-01-03"] {
            let output = invoke(day);
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("no closed month"));
        }
        five(dir);
        assert!(!invoke("2024-05-31").status.success());
        for (start, end) in [
            ("2024-01-02", "2024-05-31"),
            ("2024-01-01", "2024-05-30"),
            ("2024-01-01", "2025-01-31"),
            ("2024-05-01", "2024-04-30"),
        ] {
            metadata(dir, 17, start, end);
            assert!(!invoke("2025-02-03").status.success());
        }
        assert_eq!(count(dir, "statement_ranges"), 0);
        five(dir);
        for day in ["2024-06-01", "2024-06-02"] {
            assert!(ok(invoke(day)).contains("prague_cutoff"));
        }
        assert_eq!(count(dir, "statement_attempts"), 0);
        assert!(ok(invoke("2024-06-03")).contains("archived"));
        assert_eq!(count(dir, "statement_attempts"), 1);
    }

    #[test]
    fn range_identity_cannot_be_rebound_or_borrowed() {
        let h = home();
        let dir = h.path();
        let raw = five(dir);
        let path = dir.join("2024-17.json");
        let body: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let invoke = |day: &str| replay(dir, day, "2024-01", MULTI);
        for (field, value) in [
            ("accountId", "999"),
            ("bankId", "9999"),
            ("yearList", "2023"),
            ("idList", "6"),
        ] {
            let mut bad = body.clone();
            bad["accountStatement"]["info"][field] = value.into();
            fs::write(&path, bad.to_string()).unwrap();
            assert!(!invoke("2024-06-03").status.success());
        }
        assert_eq!(count(dir, "statement_ranges"), 0);
        fs::write(&path, body.to_string()).unwrap();
        assert!(ok(invoke("2024-06-03")).contains("archived"));
        for start in ["2024-02-01", "2024-05-01"] {
            metadata(dir, 17, start, "2024-05-31");
            assert!(!invoke("2024-06-04").status.success());
        }
        assert_eq!(count(dir, "statement_attempts"), 1);
        assert_eq!(count(dir, "statement_metadata"), 0);
        assert_eq!(count(dir, "statement_unavailable"), 0);
        assert_eq!(fs::read(dir.join("123").join(NAME)).unwrap(), raw);
    }

    #[test]
    fn complete_monthly_inventory_does_not_hide_range_or_borrow_files() {
        let h = home();
        let dir = h.path();
        let files = account_dir(dir);
        let raw = five(dir);
        let may = pdf("123", "2024-05-01 - 2024-05-31");
        write_local_pdf(files.join("2024-05-local.pdf"), &may).unwrap();
        let wrong = statement_pdf("999", FIVE, "Statement number: 17/2024");
        write_local_pdf(files.join(NAME), &wrong).unwrap();
        let invoke = |flags: &[&str]| replay(dir, "2024-06-03", "2024-05", flags);
        assert!(ok(invoke(&[])).contains("covered"));
        assert!(ok(invoke(MULTI)).contains("archived"));
        assert_eq!(fs::read(files.join(NAME)).unwrap(), wrong);
        assert_eq!(
            fs::read(files.join(NAME.replace(".pdf", "-1.pdf"))).unwrap(),
            raw
        );
        assert_eq!(fs::read(files.join("2024-05-local.pdf")).unwrap(), may);
        assert_eq!(count(dir, "statement_attempts"), 1);
        assert_eq!(count(dir, "statement_unavailable"), 0);
    }

    #[test]
    fn response_receipt_failure_rolls_back_original_and_keeps_attempt() {
        let h = home();
        let dir = h.path();
        five(dir);
        fs::write(dir.join("2024-17.pdf"), fio_page("123/2010", FIVE, "")).unwrap();
        let invoke = |flags: &[&str]| replay(dir, "2024-06-03", "2024-01", flags);
        ok(invoke(&["--multi-month", "--metadata-only"]));
        let db = Connection::open(dir.join("123.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_receipt BEFORE INSERT ON statement_range_receipts
            BEGIN SELECT RAISE(ABORT,'synthetic receipt error'); END;",
        )
        .unwrap();
        assert!(!invoke(MULTI).status.success());
        assert_eq!(count(dir, "statement_range_receipts"), 0);
        db.query_row(
            "SELECT 1 FROM statement_ranges WHERE original IS NULL",
            [],
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(fs::read_dir(dir.join("123")).unwrap().count(), 0);
        assert!(ok(invoke(MULTI)).contains("daily_limit"));
    }

    #[test]
    fn numberless_by_id_response_recovers_only_exact_receipted_bytes() {
        let h = home();
        let dir = h.path();
        five(dir);
        let raw = fio_page("123/2010", FIVE, "");
        fs::write(dir.join("2024-17.pdf"), &raw).unwrap();
        let invoke = || replay(dir, "2024-06-03", "2024-01", MULTI);
        assert!(ok(invoke()).contains("archived"));
        let target = dir.join("123").join(NAME);
        assert_eq!(fs::read(&target).unwrap(), raw);
        let db = Connection::open(dir.join("123.sqlite")).unwrap();
        db.query_row(
            "SELECT 1 FROM statement_range_receipts WHERE source='fixture:lastStatement+by-id'
            AND year=2024 AND number=17 AND length(sha256)=32",
            [],
            |_| Ok(()),
        )
        .unwrap();
        for f in ["lastStatement", "2024-17.json", "2024-17.pdf"] {
            fs::remove_file(dir.join(f)).unwrap();
        }
        fs::remove_file(&target).unwrap();
        assert!(ok(invoke()).contains("daily_limit"));
        assert!(ok(invoke()).contains("daily_limit"));
        assert_eq!(fs::read(&target).unwrap(), raw);
        assert_eq!(fs::read_dir(dir.join("123")).unwrap().count(), 1);
        assert_eq!(count(dir, "statement_attempts"), 1);
        // A re-rendered PDF with identical header fields is not the response.
        let modified = fio_page("123/2010", FIVE, "Different content");
        fs::write(&target, &modified).unwrap();
        ok(invoke());
        assert_eq!(fs::read(&target).unwrap(), modified);
        let restored = target.with_file_name(NAME.replace(".pdf", "-1.pdf"));
        assert_eq!(fs::read(&restored).unwrap(), raw);
        fs::remove_file(&restored).unwrap();
        db.execute("UPDATE statement_ranges SET original=?", [&modified])
            .unwrap();
        assert!(!invoke().status.success());
        assert!(!restored.exists());
        db.execute("UPDATE statement_ranges SET original=?", [&raw])
            .unwrap();
        db.execute(
            "UPDATE statement_range_receipts SET source='lastStatement+by-id'",
            [],
        )
        .unwrap();
        assert!(!invoke().status.success());
        db.execute("DELETE FROM statement_range_receipts", [])
            .unwrap();
        assert!(!invoke().status.success());
        assert!(!restored.exists());
        assert_eq!(count(dir, "statement_unavailable"), 0);
    }

    #[test]
    fn numberless_detached_file_needs_independent_response_before_deduplication() {
        let h = home();
        let dir = h.path();
        five(dir);
        let files = account_dir(dir);
        let raw = fio_page("123/2010", FIVE, "");
        write_local_pdf(files.join(NAME), &raw).unwrap();
        fs::remove_file(dir.join("2024-17.pdf")).unwrap();
        let invoke = |day: &str| replay(dir, day, "2024-01", MULTI);
        assert!(!invoke("2024-06-03").status.success());
        let db = Connection::open(dir.join("123.sqlite")).unwrap();
        db.query_row(
            "SELECT 1 FROM statement_ranges WHERE original IS NULL",
            [],
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(count(dir, "statement_range_receipts"), 0);
        fs::write(dir.join("2024-17.pdf"), &raw).unwrap();
        assert!(ok(invoke("2024-06-04")).contains("archived"));
        fs::remove_file(dir.join("2024-17.pdf")).unwrap();
        assert!(ok(invoke("2024-06-05")).contains("range_present"));
        assert_eq!(count(dir, "statement_attempts"), 2);
        assert_eq!(count(dir, "statement_range_receipts"), 1);
        assert_eq!(fs::read_dir(&files).unwrap().count(), 1);
        assert_eq!(fs::read(files.join(NAME)).unwrap(), raw);
    }

    #[test]
    fn by_id_does_not_override_invalid_headers_or_ambiguous_identity() {
        let h = home();
        let dir = h.path();
        five(dir);
        for (i, (account, period, identity)) in [
            ("999/2010", FIVE, ""),
            ("123/0100", FIVE, ""),
            ("123/2010", "2024-02-01 - 2024-05-31", ""),
            ("123/2010", "2024-01-01 - 2024-05-30", ""),
            ("123/2010", FIVE, "Výpis č. 18/2024"),
            ("123/2010", FIVE, "Výpis č. 17/"),
            ("123/2010", FIVE, "Statement number: 17/2024 extra"),
            (
                "123/2010",
                FIVE,
                "Statement number: 17/2024\nStatement no. 17/2024",
            ),
            (
                "123/2010",
                FIVE,
                "Statement number: 17/2024\nVýpis č. 17/2023",
            ),
            (
                "123/2010",
                FIVE,
                "Statement number: 17/2024\nStatement ID: missing",
            ),
            ("123/2010", FIVE, "17/2024"),
            ("123/2010", FIVE, "Statement number: 2024/2024"),
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(dir.join("2024-17.pdf"), fio_page(account, period, identity)).unwrap();
            let day = format!("2024-06-{:02}", i + 3);
            assert!(
                !replay(dir, &day, "2024-01", MULTI).status.success(),
                "case {i}"
            );
            assert_eq!(count(dir, "statement_attempts"), i + 1);
        }
        assert_eq!(count(dir, "statement_range_receipts"), 0);
        assert_eq!(count(dir, "statement_unavailable"), 0);
        assert_eq!(fs::read_dir(dir.join("123")).unwrap().count(), 0);
        fs::write(
            dir.join("2024-17.pdf"),
            fio_page("123/2010", FIVE, "Výpis č. 17/2024"),
        )
        .unwrap();
        assert!(ok(replay(dir, "2024-06-18", "2024-01", MULTI)).contains("archived"));
    }

    #[test]
    fn range_pdf_requires_exact_identity_account_and_dates() {
        let h = home();
        let dir = h.path();
        five(dir);
        for (i, (account, period, identity)) in [
            ("999", FIVE, "Statement number: 17/2024"),
            (
                "123",
                "2024-01-01 - 2024-04-30",
                "Statement number: 17/2024",
            ),
            ("123", FIVE, "Statement number: 18/2024"),
            ("123", FIVE, "Statement number: 17/2023"),
            ("123", FIVE, "Statement number:"),
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(
                dir.join("2024-17.pdf"),
                statement_pdf(account, period, identity),
            )
            .unwrap();
            let day = format!("2024-06-{:02}", i + 3);
            assert!(!replay(dir, &day, "2024-01", MULTI).status.success());
            assert!(ok(replay(dir, &day, "2024-01", MULTI)).contains("daily_limit"));
            assert_eq!(count(dir, "statement_attempts"), i + 1);
        }
        assert_eq!(fs::read_dir(dir.join("123")).unwrap().count(), 0);
        assert_eq!(count(dir, "statement_unavailable"), 0);
        five(dir);
        assert!(ok(replay(dir, "2024-06-08", "2024-01", MULTI)).contains("archived"));
    }

    #[test]
    fn existing_prefix_is_authoritative_without_sqlite() {
        let h = home();
        let dir = h.path();
        let files = account_dir(dir);
        let original = pdf("00123", "01.12.2023 - 31.12.2023");
        write_local_pdf(files.join("2023-12-existing arbitrary name.pdf"), &original).unwrap();
        assert!(ok(replay(dir, "2024-01-03", "2023-12", &[])).contains("covered"));
        assert_eq!(count(dir, "statement_attempts"), 0);
        assert_eq!(count(dir, "statements"), 0);
        assert_eq!(fs::read_dir(files).unwrap().count(), 1);
    }
    #[test]
    fn invalid_borrowed_partial_and_unsafe_files_do_not_count() {
        use std::os::unix::fs::symlink;
        let h = home();
        let dir = h.path();
        let files = account_dir(dir);
        let original = pdf("123", "01.12.2023 - 31.12.2023");
        for name in [
            "other.pdf",
            "2023-12-incomplete.pdf.part",
            "2023-11-wrong-name.pdf",
        ] {
            write_local_pdf(files.join(name), &original).unwrap();
        }
        let writable = files.join("2023-12-group-writable.pdf");
        write_local_pdf(&writable, &original).unwrap();
        private(&writable, 0o660);
        let collision = files.join("2023-12-fio-9.pdf");
        write_local_pdf(&collision, b"%PDF-1.4\nbroken\n%%EOF").unwrap();
        write_local_pdf(
            files.join("2023-12-other.pdf"),
            pdf("999", "2023-12-01 - 2023-12-31"),
        )
        .unwrap();
        write_local_pdf(
            files.join("2023-12-wrong.pdf"),
            pdf("123", "2023-12-01 - 2023-12-30"),
        )
        .unwrap();
        symlink(files.join("other.pdf"), files.join("2023-12-link.pdf")).unwrap();
        fs::hard_link(files.join("other.pdf"), files.join("2023-12-hardlink.pdf")).unwrap();
        metadata(dir, 9, "2023-12-01", "2023-12-31");
        fs::write(dir.join("2023-9.pdf"), &original).unwrap();
        let invoke = || replay(dir, "2024-01-03", "2023-12", &[]);
        assert!(ok(invoke()).contains("archived"));
        let saved = files.join("2023-12-fio-9-1.pdf");
        assert_eq!(fs::read(&saved).unwrap(), original);
        assert_eq!(
            fs::metadata(&saved).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read(collision).unwrap(), b"%PDF-1.4\nbroken\n%%EOF");
        fs::remove_file(dir.join("2023-9.pdf")).unwrap();
        assert!(ok(invoke()).contains("covered"));
        assert_eq!(count(dir, "statement_attempts"), 1);
        assert_eq!(fs::read_dir(files).unwrap().count(), 10);
    }
    #[test]
    fn day_three_and_newest_first_then_previous_number() {
        let h = home();
        let dir = h.path();
        metadata(dir, 9, "2023-12-01", "2023-12-31");
        fs::write(
            dir.join("2023-9.pdf"),
            pdf("123", "2023-12-01 - 2023-12-31"),
        )
        .unwrap();
        assert!(ok(replay(dir, "2024-01-02", "2023-12", &[])).contains("covered"));
        assert_eq!(count(dir, "statement_metadata"), 0);
        assert!(
            ok(replay(dir, "2024-01-03", "2023-11", &["--metadata-only"])).contains("verified")
        );
        assert_eq!(count(dir, "statement_attempts"), 0);
        fs::remove_file(dir.join("lastStatement")).unwrap();
        assert!(ok(replay(dir, "2024-01-03", "2023-11", &[])).contains("2023-12-01"));
        assert!(ok(replay(dir, "2024-01-03", "2023-11", &[])).contains("daily_limit"));
        metadata(dir, 8, "2023-11-01", "2023-11-30");
        fs::remove_file(dir.join("lastStatement")).unwrap();
        fs::write(
            dir.join("2023-8.pdf"),
            pdf("123", "2023-11-01 - 2023-11-30"),
        )
        .unwrap();
        assert!(ok(replay(dir, "2024-01-04", "2023-11", &[])).contains("2023-11-01"));
        assert_eq!(count(dir, "statement_attempts"), 2);
    }
    #[test]
    fn numeric_hints_require_by_id_before_pdf_at_year_boundary() {
        for hint in ["9\r\n", "009", "2023/009", "9;2023"] {
            let h = home();
            let dir = h.path();
            // The eligible gap is December of the previous year. Only
            // official statement 9 has a metadata fixture, never number 12.
            metadata(dir, 9, "2023-12-01", "2023-12-31");
            fs::write(dir.join("lastStatement"), hint).unwrap();
            let invoke = |args: &[&str]| replay(dir, "2024-01-03", "2023-12", args);
            assert!(ok(invoke(&["--metadata-only"])).contains("verified"));
            assert_eq!(count(dir, "statement_attempts"), 0);
            let db = Connection::open(dir.join("123.sqlite")).unwrap();
            db.query_row(
                "SELECT 1 FROM statement_metadata WHERE month='2023-12-01' AND year=2023 AND number=9",
                [], |_| Ok(()),
            ).unwrap();

            fs::remove_file(dir.join("lastStatement")).unwrap();
            fs::remove_file(dir.join("2023-9.json")).unwrap();
            let original = pdf("123", "2023-12-01 - 2023-12-31");
            fs::write(dir.join("2023-9.pdf"), &original).unwrap();
            assert!(ok(invoke(&[])).contains("archived"));
            assert_eq!(
                fs::read(dir.join("123/2023-12-fio-9.pdf")).unwrap(),
                original
            );
            assert!(ok(invoke(&[])).contains("covered"));
            assert_eq!(count(dir, "statement_attempts"), 1);
        }
    }

    #[test]
    fn numeric_discovery_does_not_try_alternative_keys() {
        let h = home();
        let dir = h.path();
        // Leave otherwise valid decoys for a month-number fallback, a
        // different number, and an out-of-year latest response.
        metadata(dir, 12, "2023-12-01", "2023-12-31");
        metadata(dir, 8, "2023-12-01", "2023-12-31");
        metadata(dir, 9, "2024-01-01", "2024-01-31");
        let invoke = || replay(dir, "2024-01-03", "2023-12", &["--metadata-only"]);
        fs::write(dir.join("lastStatement"), "9").unwrap();
        assert!(!invoke().status.success());
        metadata(dir, 9, "2023-12-01", "2023-12-31");
        for hint in [
            "2024/9",
            "9-2024",
            "9/12",
            "2023/9/1",
            "2023/009/8",
            "000",
            "2023",
        ] {
            fs::write(dir.join("lastStatement"), hint).unwrap();
            let output = invoke();
            assert!(!output.status.success());
            assert!(!String::from_utf8_lossy(&output.stderr).contains(hint));
        }
        assert_eq!(count(dir, "statement_metadata"), 0);
        assert_eq!(count(dir, "statement_attempts"), 0);
        assert_eq!(count(dir, "statement_unavailable"), 0);
    }

    #[test]
    fn no_early_pdf_or_unverified_year() {
        let h = home();
        let dir = h.path();
        let invoke = || replay(dir, "2024-03-02", "2024-01", &[]);
        for raw in [
            r#"{"idList":7}"#,
            r#"{"yearList":2024,"idList":7,"accountId":"999","bankId":"2010"}"#,
            "HTTP 404",
            "rate limited",
            "timeout",
        ] {
            fs::write(dir.join("lastStatement"), raw).unwrap();
            assert!(!invoke().status.success());
        }
        metadata(dir, 7, "2024-02-01", "2024-02-29");
        fs::write(dir.join("lastStatement"), "2024/7").unwrap();
        fs::write(
            dir.join("2024-7.pdf"),
            pdf("123", "2024-02-01 - 2024-02-29"),
        )
        .unwrap();
        assert!(!invoke().status.success());
        assert_eq!(count(dir, "statement_metadata"), 0);
        assert_eq!(count(dir, "statement_attempts"), 0);
        assert_eq!(count(dir, "statement_unavailable"), 0);
        assert!(ok(replay(dir, "2024-03-03", "2024-01", &[])).contains("archived"));
    }
    #[test]
    fn incorrect_by_id_headers_never_authorize_pdf() {
        let h = home();
        let dir = h.path();
        metadata(dir, 5, "2024-02-01", "2024-02-29");
        fs::write(dir.join("lastStatement"), "005").unwrap();
        let file = dir.join("2024-5.json");
        let original: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        for (field, val) in [
            ("accountId", "999"),
            ("bankId", "1234"),
            ("yearList", "2023"),
            ("idList", "2"),
            ("dateStart", "2024-02-02"),
            ("dateEnd", "2024-02-28"),
        ] {
            let mut bad = original.clone();
            bad["accountStatement"]["info"][field] = val.into();
            fs::write(&file, bad.to_string()).unwrap();
            assert!(!replay(dir, "2024-03-03", "2024-02", &[]).status.success());
        }
        // Even a full calendar month is insufficient if it is the wrong one.
        metadata(dir, 5, "2024-01-01", "2024-01-31");
        fs::write(dir.join("lastStatement"), "5/2024").unwrap();
        assert!(!replay(dir, "2024-03-03", "2024-02", &[]).status.success());
        assert_eq!(count(dir, "statement_attempts"), 0);
        assert_eq!(count(dir, "statement_metadata"), 0);
        assert_eq!(count(dir, "statement_unavailable"), 0);
    }
    #[test]
    fn failed_attempts_retry_only_next_day_and_never_prove_absence() {
        let h = home();
        let dir = h.path();
        metadata(dir, 7, "2024-02-01", "2024-02-29");
        let file = dir.join("2024-7.pdf");
        for (day, data, status) in [
            ("2024-03-03", None, "transient"),
            ("2024-03-04", Some(b"HTTP 404".to_vec()), "malformed"),
            (
                "2024-03-05",
                Some(pdf("999", "2024-02-01 - 2024-02-29")),
                "unverified",
            ),
            (
                "2024-03-06",
                Some(pdf("123", "2024-02-01 - 2024-02-28")),
                "unverified",
            ),
        ] {
            if let Some(data) = data {
                fs::write(&file, data).unwrap();
            }
            assert!(!replay(dir, day, "2024-02", &[]).status.success());
            let db = Connection::open(dir.join("123.sqlite")).unwrap();
            assert_eq!(
                db.query_row(
                    "SELECT outcome FROM statement_attempts WHERE day=?",
                    [day],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
                status
            );
            assert!(ok(replay(dir, day, "2024-02", &[])).contains("daily_limit"));
            assert_eq!(count(dir, "statement_unavailable"), 0);
            assert_eq!(fs::read_dir(dir.join("123")).unwrap().count(), 0);
        }
        fs::write(&file, pdf("123", "2024-02-01 - 2024-02-29")).unwrap();
        assert!(ok(replay(dir, "2024-03-07", "2024-02", &[])).contains("archived"));
    }
    #[test]
    fn legacy_bytes_and_pending_publication_recover_offline() {
        let h = home();
        let dir = h.path();
        let invoke = || replay(dir, "2024-01-03", "2023-12", &[]);
        let db = Connection::open(dir.join("123.sqlite")).unwrap();
        private(&dir.join("123.sqlite"), 0o600);
        db.execute_batch("CREATE TABLE statements(month TEXT PRIMARY KEY, number INTEGER NOT NULL, original BLOB NOT NULL, archived_day TEXT NOT NULL);
        CREATE TABLE statement_attempts(day TEXT PRIMARY KEY,month TEXT NOT NULL,number INTEGER NOT NULL,outcome TEXT NOT NULL);
        INSERT INTO statement_attempts VALUES('2024-01-03','2023-12-01',6,'pending');").unwrap();
        let bytes = pdf("123", "2023-12-01 - 2023-12-31");
        db.execute(
            "INSERT INTO statements VALUES('2023-12-01',6,?,'2024-01-03')",
            [&bytes],
        )
        .unwrap();
        for _ in 0..2 {
            assert!(ok(invoke()).contains("covered"));
            let file = dir.join("123/2023-12-fio-6.pdf");
            assert_eq!(fs::read(&file).unwrap(), bytes);
            fs::remove_file(file).unwrap();
        }
        assert_eq!(
            db.query_row("SELECT original FROM statements", [], |r| r
                .get::<_, Vec<u8>>(0))
                .unwrap(),
            bytes
        );
        assert_eq!(
            db.query_row("SELECT outcome FROM statement_attempts", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "archived"
        );
    }
    #[test]
    fn only_dated_issuer_absence_skips_a_month() {
        let h = home();
        let dir = h.path();
        let invoke = || replay(dir, "2024-01-04", "2023-12", &[]);
        assert!(!invoke().status.success());
        let db = Connection::open(dir.join("123.sqlite")).unwrap();
        db.execute(
            "INSERT INTO statement_unavailable VALUES('2023-12-01','HTTP 404','2024-01-03')",
            [],
        )
        .unwrap();
        assert!(!invoke().status.success());
        db.execute(
            "UPDATE statement_unavailable SET evidence=?",
            [r#"{"issuer_reference":"Synthetic A","confirmed_on":"2024-01-02"}"#],
        )
        .unwrap();
        assert!(ok(invoke()).contains("covered"));
        assert_eq!(count(dir, "statement_attempts"), 0);
    }
    #[test]
    fn isolated_pdf_directory_and_verified_older_year_hint() {
        let h = home();
        let dir = h.path();
        let files = dir.join("dedicated");
        fs::create_dir(&files).unwrap();
        private(&files, 0o700);
        let info = dir.join("issuer.json");
        metadata(dir, 3, "2023-12-01", "2023-12-31");
        fs::rename(dir.join("2023-3.json"), &info).unwrap();
        private(&info, 0o600);
        fs::remove_file(dir.join("lastStatement")).unwrap();
        let invoke = || {
            replay(
                dir,
                "2024-01-03",
                "2023-12",
                &[
                    "--statement-info",
                    info.to_str().unwrap(),
                    "--pdf-dir",
                    files.to_str().unwrap(),
                ],
            )
        };
        // A local hint alone cannot authorize a PDF. Recheck by-id first.
        assert!(!invoke().status.success());
        assert_eq!(count(dir, "statement_attempts"), 0);
        fs::copy(&info, dir.join("2023-3.json")).unwrap();
        fs::write(
            dir.join("2023-3.pdf"),
            pdf("123", "01.12.2023 - 31.12.2023"),
        )
        .unwrap();
        assert!(ok(invoke()).contains("archived"));
        assert!(files.join("2023-12-fio-3.pdf").is_file());
        assert!(!dir.join("123").exists());
    }
    #[test]
    fn earlier_explicit_latest_expires_and_new_issuance_wins() {
        let h = home();
        let dir = h.path();
        metadata(dir, 7, "2022-12-01", "2022-12-31");
        fs::write(dir.join("lastStatement"), "007/2022\r\n").unwrap();
        let invoke = |day: &str, args: &[&str]| replay(dir, day, "2022-12", args);
        let result = ok(invoke("2025-02-03", &["--metadata-only"]));
        assert!(result.contains("verified") && result.contains("2022-12-01"));
        assert_eq!(count(dir, "statement_attempts"), 0);
        let db = Connection::open(dir.join("123.sqlite")).unwrap();
        db.query_row(
            "SELECT 1 FROM statement_latest WHERE observed_day='2025-02-03'
            AND month='2022-12-01' AND year=2022 AND number=7
            AND source='fixture:lastStatement+by-id'",
            [],
            |_| Ok(()),
        )
        .unwrap();
        fs::remove_file(dir.join("lastStatement")).unwrap();
        fs::remove_file(dir.join("2022-7.json")).unwrap();
        let original = pdf("123", "2022-12-01 - 2022-12-31");
        fs::write(dir.join("2022-7.pdf"), &original).unwrap();
        assert!(ok(invoke("2025-02-03", &[])).contains("archived"));
        assert!(ok(invoke("2025-02-03", &[])).contains("daily_limit"));
        // Yesterday's observation is retained for audit only. An unavailable
        // latest endpoint cannot extend it into today.
        assert!(!invoke("2025-02-04", &[]).status.success());
        assert_eq!(count(dir, "statement_attempts"), 1);
        metadata(dir, 2, "2025-01-01", "2025-01-31");
        fs::write(
            dir.join("2025-2.pdf"),
            pdf("123", "2025-01-01 - 2025-01-31"),
        )
        .unwrap();
        assert!(ok(invoke("2025-02-04", &[])).contains("2025-01-01"));
        assert_eq!(count(dir, "statement_attempts"), 2);
        assert_eq!(count(dir, "statement_unavailable"), 0);
        assert_eq!(
            fs::read(dir.join("123/2022-12-fio-7.pdf")).unwrap(),
            original
        );
    }

    #[test]
    fn older_year_requires_independent_matching_header() {
        let h = home();
        let dir = h.path();
        metadata(dir, 8, "2022-11-01", "2022-11-30");
        fs::write(dir.join("lastStatement"), "2022;008").unwrap();
        let file = dir.join("2022-8.json");
        let body: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        fs::remove_file(&file).unwrap();
        let invoke = || replay(dir, "2025-02-03", "2022-11", &[]);
        assert!(!invoke().status.success());
        for (field, val) in [
            ("accountId", "999"),
            ("bankId", "1111"),
            ("yearList", "2023"),
            ("idList", "7"),
            ("dateStart", "2022-11-02"),
            ("dateEnd", "2022-12-31"),
        ] {
            let mut bad = body.clone();
            bad["accountStatement"]["info"][field] = val.into();
            fs::write(&file, bad.to_string()).unwrap();
            assert!(!invoke().status.success());
        }
        // A bare ID cannot use the older year's file as a fallback.
        fs::write(file, body.to_string()).unwrap();
        fs::write(dir.join("lastStatement"), "8").unwrap();
        assert!(!invoke().status.success());
        for table in [
            "statement_metadata",
            "statement_latest",
            "statement_unavailable",
            "statement_attempts",
        ] {
            assert_eq!(count(dir, table), 0);
        }
    }

    #[test]
    fn archived_older_latest_allows_only_verified_same_year_predecessor() {
        let h = home();
        let dir = h.path();
        let files = account_dir(dir);
        let original = pdf("123", "2022-12-01 - 2022-12-31");
        write_local_pdf(files.join("2022-12-existing.pdf"), &original).unwrap();
        metadata(dir, 6, "2022-11-01", "2022-11-30");
        metadata(dir, 7, "2022-12-01", "2022-12-31");
        fs::write(
            dir.join("2022-6.pdf"),
            pdf("123", "2022-11-01 - 2022-11-30"),
        )
        .unwrap();
        let invoke = |day: &str| replay(dir, day, "2022-11", &[]);
        assert!(ok(invoke("2025-03-03")).contains("2022-11-01"));
        assert!(ok(invoke("2025-03-03")).contains("daily_limit"));
        assert!(ok(invoke("2025-03-04")).contains("up_to_latest"));
        assert_eq!(fs::read_dir(&files).unwrap().count(), 2);
        assert_eq!(
            fs::read(files.join("2022-12-existing.pdf")).unwrap(),
            original
        );
        assert_eq!(count(dir, "statement_attempts"), 1);
        assert_eq!(count(dir, "statement_unavailable"), 0);
        assert_eq!(count(dir, "statement_latest"), 2);
    }

    #[test]
    fn archived_january_bound_does_not_invent_previous_annual_series() {
        let h = home();
        let dir = h.path();
        write_local_pdf(
            account_dir(dir).join("2022-01-local.pdf"),
            pdf("123", "2022-01-01 - 2022-01-31"),
        )
        .unwrap();
        metadata(dir, 12, "2021-12-01", "2021-12-31");
        metadata(dir, 1, "2022-01-01", "2022-01-31");
        fs::write(dir.join("lastStatement"), "2022/1").unwrap();
        let result = ok(replay(dir, "2025-02-03", "2021-12", &[]));
        assert!(result.contains("deferred") && result.contains("missing_annual_evidence"));
        assert_eq!(count(dir, "statement_metadata"), 1);
        assert_eq!(count(dir, "statement_attempts"), 0);
        assert_eq!(count(dir, "statement_unavailable"), 0);
    }

    #[test]
    fn older_bound_cannot_override_newer_local_evidence_or_range() {
        let h = home();
        let dir = h.path();
        let files = account_dir(dir);
        metadata(dir, 1, "2022-01-01", "2022-01-31");
        write_local_pdf(
            files.join("2023-02-issued.pdf"),
            pdf("123", "2023-02-01 - 2023-02-28"),
        )
        .unwrap();
        assert!(!replay(dir, "2025-03-03", "2022-01", &[]).status.success());
        assert_eq!(count(dir, "statement_latest"), 0);
        fs::remove_file(files.join("2023-02-issued.pdf")).unwrap();
        let db = Connection::open(dir.join("123.sqlite")).unwrap();
        db.execute(
            "INSERT INTO statements VALUES('2022-01-01',2,?,'2022-02-04')",
            [pdf("123", "2022-01-01 - 2022-01-31")],
        )
        .unwrap();
        assert!(!replay(dir, "2025-03-03", "2022-01", &[]).status.success());
        assert_eq!(count(dir, "statement_latest"), 0);
        assert_eq!(count(dir, "statement_metadata"), 0);
        metadata(dir, 2, "2022-01-01", "2022-01-31");
        assert!(ok(replay(dir, "2025-03-03", "2024-01", &[])).contains("up_to_latest"));
        assert_eq!(count(dir, "statement_attempts"), 0);
        assert_eq!(count(dir, "statement_unavailable"), 0);
    }

    #[test]
    fn later_explicit_year_cannot_bypass_prague_cutoff() {
        let h = home();
        let dir = h.path();
        metadata(dir, 3, "2025-01-01", "2025-01-31");
        fs::write(dir.join("lastStatement"), "2025/3").unwrap();
        fs::write(
            dir.join("2025-3.pdf"),
            pdf("123", "2025-01-01 - 2025-01-31"),
        )
        .unwrap();
        let invoke = |day: &str| replay(dir, day, "2024-12", &[]);
        assert!(ok(invoke("2025-02-02")).contains("prague_cutoff"));
        for table in [
            "statement_metadata",
            "statement_latest",
            "statement_unavailable",
            "statement_attempts",
        ] {
            assert_eq!(count(dir, table), 0);
        }
        assert!(ok(invoke("2025-02-03")).contains("2025-01-01"));
        assert_eq!(count(dir, "statement_attempts"), 1);
    }

    #[test]
    fn no_cross_year_guess_or_automatic_absence() {
        let h = home();
        let dir = h.path();
        let files = account_dir(dir);
        write_local_pdf(
            files.join("2024-01-local.pdf"),
            pdf("123", "2024-01-01 - 2024-01-31"),
        )
        .unwrap();
        metadata(dir, 1, "2024-01-01", "2024-01-31");
        let invoke = || replay(dir, "2024-02-03", "2023-12", &[]);
        assert!(ok(invoke()).contains("missing_annual_evidence"));
        fs::remove_file(dir.join("lastStatement")).unwrap();
        assert!(!invoke().status.success());
        assert_eq!(count(dir, "statement_attempts"), 0);
        assert_eq!(count(dir, "statement_unavailable"), 0);
    }

    #[test]
    fn account_alias_and_unsafe_directory() {
        let h = home();
        let dir = h.path();
        let lock_path = dir.join("123.lock");
        let lock = fs::File::create(&lock_path).unwrap();
        private(&lock_path, 0o600);
        lock.lock().unwrap();
        let invoke = || {
            Command::new(env!("CARGO_BIN_EXE_fio-fetcher"))
                .env_clear()
                .env("HOME", dir)
                .args(["statements", "--account", "00123", "--data-dir"])
                .arg(dir)
                .args([
                    "--response-file",
                    "unused",
                    "--as-of",
                    "2024-01-02",
                    "--from-month",
                    "2023-12",
                ])
                .output()
                .unwrap()
        };
        assert!(!invoke().status.success());
        drop(lock);
        std::os::unix::fs::symlink(dir, dir.join("00123")).unwrap();
        assert!(!invoke().status.success());
        fs::remove_file(dir.join("00123")).unwrap();
        ok(invoke());
        assert!(!replay(dir, "2024-01-02", "2023-12", &[]).status.success());
        assert!(!dir.join("123.sqlite").exists());
    }
}

mod profiles {
    use super::*;
    use serde_json::{Value, json};

    fn named(h: &Path, cmd: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_fio-fetcher"))
            .env_clear()
            .env("HOME", h)
            .env("XDG_CONFIG_HOME", h)
            .arg(cmd)
            .args(["--profile", "example"])
            .args(args)
            .output()
            .unwrap()
    }

    fn setup(h: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let config_dir = h.join("fio-fetcher");
        fs::create_dir(&config_dir).unwrap();
        let data = config_dir.join("archive");
        fs::create_dir(&data).unwrap();
        private(&data, 0o700);
        let pdf = config_dir.join("pdf");
        fs::create_dir(&pdf).unwrap();
        private(&pdf, 0o700);
        let cfg = config_dir.join("archive.toml");
        fs::write(
            &cfg,
            r#"
[accounts.example]
account_id = "123"
data_dir = "archive"
token_file = "unused-in-replay"
pdf_dir = "pdf"
"#,
        )
        .unwrap();
        private(&cfg, 0o600);
        (cfg, data)
    }

    #[test]
    fn named_sync_and_statements_use_config_without_opening_token_for_replay() {
        let h = home();
        let (_, data) = setup(h.path());
        let d = (chrono::Utc::now().date_naive() - chrono::Days::new(1)).to_string();
        let response = h.path().join("fixture.json");
        fs::write(
            &response,
            json!({"accountStatement":{"info":{
            "accountId":"123","bankId":2010,"dateStart":d,"dateEnd":d
        },"transactionList":null}})
            .to_string(),
        )
        .unwrap();
        let out: Value = serde_json::from_str(&ok(named(
            h.path(),
            "sync",
            &[
                "--response-file",
                response.to_str().unwrap(),
                "--from-date",
                &d,
                "--to-date",
                &d,
            ],
        )))
        .unwrap();
        assert_eq!(out["completed_periods_this_run"], 1);
        assert!(data.join("123.sqlite").exists());
        assert!(!data.join("unused-in-replay").exists());
        ok(named(
            h.path(),
            "statements",
            &[
                "--response-file",
                h.path().to_str().unwrap(),
                "--from-month",
                "2025-01",
                "--as-of",
                "2025-01-03",
            ],
        ));
        assert!(!data.join("123").exists());
        assert!(
            ok(named(
                h.path(),
                "statements",
                &[
                    "--response-file",
                    h.path().to_str().unwrap(),
                    "--from-month",
                    "2025-01",
                    "--as-of",
                    "2025-01-03",
                    "--pdf-dir",
                    h.path().to_str().unwrap(),
                ]
            ))
            .contains("covered")
        );
    }

    #[test]
    fn named_multi_month_metadata_and_next_day_replay_use_profile_paths() {
        let h = home();
        let dir = h.path();
        let (cfg, data) = setup(dir);
        let pdf_dir = cfg.parent().unwrap().join("pdf");
        let raw = statements::five(dir);
        let invoke = |day: &str, metadata_only: bool| -> Value {
            let mut args = vec![
                "--response-file",
                dir.to_str().unwrap(),
                "--multi-month",
                "--from-month",
                "2024-01",
                "--as-of",
                day,
            ];
            if metadata_only {
                args.push("--metadata-only");
            }
            serde_json::from_str(&ok(named(dir, "statements", &args))).unwrap()
        };
        let metadata = invoke("2024-06-03", true);
        assert_eq!(metadata["status"], "verified");
        assert_eq!(
            metadata["range"],
            json!({"start":"2024-01-01","end":"2024-05-31"})
        );
        assert_eq!(fs::read_dir(&pdf_dir).unwrap().count(), 0);
        assert_eq!(invoke("2024-06-03", false)["archived"], metadata["range"]);
        fs::remove_file(dir.join("2024-17.pdf")).unwrap();
        let replay = invoke("2024-06-04", true);
        assert_eq!(replay["status"], "range_present");
        assert_eq!(replay["attempted"], false);
        assert_eq!(replay["range"], metadata["range"]);
        let files = fs::read_dir(pdf_dir)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(fs::read(files[0].path()).unwrap(), raw);
        assert!(!data.join("123").exists());
        let db = Connection::open(data.join("123.sqlite")).unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM statement_attempts", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn wrong_profile_and_inline_secrets_are_rejected_without_echoing_values() {
        let h = home();
        let (cfg, data) = setup(h.path());
        private(&cfg, 0o644);
        let unsafe_config = named(h.path(), "migrate", &[]);
        assert!(!unsafe_config.status.success());
        assert!(String::from_utf8_lossy(&unsafe_config.stderr).contains("chmod 600"));
        private(&cfg, 0o600);
        let out = named(
            h.path(),
            "migrate",
            &["--account", "123", "--data-dir", data.to_str().unwrap()],
        );
        assert!(!out.status.success());
        fs::write(
            &cfg,
            "[accounts.other]\naccount_id='123'\ndata_dir='archive'",
        )
        .unwrap();
        assert!(!named(h.path(), "migrate", &[]).status.success());
        fs::write(&cfg, "[accounts.example]\naccount_id='123'\ndata_dir='archive'\ntoken='synthetic-private-marker'").unwrap();
        let out = named(h.path(), "migrate", &[]);
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("synthetic-private-marker"));
        assert!(!data.join("123.sqlite").exists());
    }

    #[test]
    fn status_and_doctor_read_legacy_schema_without_migration() {
        let h = home();
        let (cfg, data) = setup(h.path());
        let path = data.join("123.sqlite");
        assert!(!named(h.path(), "status", &[]).status.success());
        assert!(!path.exists());
        let db = Connection::open(&path).unwrap();
        private(&path, 0o600);
        db.execute_batch(
            "CREATE TABLE state(key TEXT PRIMARY KEY,value TEXT);
            CREATE TABLE periods(start TEXT,end TEXT,observed_utc INTEGER);
            CREATE TABLE transactions(id INTEGER PRIMARY KEY);
            INSERT INTO transactions VALUES(1);",
        )
        .unwrap();
        let today = chrono::Utc::now().date_naive();
        let observed = chrono::Utc::now().timestamp();
        for (start, end) in [
            (today - chrono::Days::new(4), today - chrono::Days::new(3)),
            (today - chrono::Days::new(2), today - chrono::Days::new(1)),
            (today - chrono::Days::new(10), today - chrono::Days::new(9)),
        ] {
            db.execute(
                "INSERT INTO periods VALUES(?,?,?)",
                rusqlite::params![start, end, observed],
            )
            .unwrap();
        }
        let status: Value = serde_json::from_str(&ok(named(h.path(), "status", &[]))).unwrap();
        assert_eq!(status["coverage"].as_array().unwrap().len(), 2);
        assert_eq!(status["transaction_count"], 1);
        assert_eq!(status["fresh"], true);
        assert_eq!(status["schema_version"], 0);
        assert_eq!(status["account_identity"], "unknown_legacy");
        let missing = named(h.path(), "doctor", &[]);
        assert!(!missing.status.success());
        assert!(String::from_utf8_lossy(&missing.stdout).contains("inaccessible"));
        let credential = cfg.parent().unwrap().join("unused-in-replay");
        fs::write(&credential, "").unwrap(); // Empty is readable: doctor never reads credential content.
        private(&credential, 0o600);
        let doctor: Value = serde_json::from_str(&ok(named(h.path(), "doctor", &[]))).unwrap();
        assert_eq!(doctor["archive"]["integrity"], "ok");
        assert_eq!(doctor["credential_access"], "readable");
        db.execute("UPDATE periods SET observed_utc=0", []).unwrap();
        assert!(!named(h.path(), "doctor", &[]).status.success());
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
                .unwrap(),
            0
        );
        assert!(!data.join("123.lock").exists());
        db.execute_batch("PRAGMA user_version=1").unwrap();
        assert!(!named(h.path(), "status", &[]).status.success());
        db.execute("INSERT INTO state VALUES('archive_account',?)", ["456"])
            .unwrap();
        assert!(!named(h.path(), "status", &[]).status.success());
        db.execute("UPDATE state SET value='123'", []).unwrap();
        let status: Value = serde_json::from_str(&ok(named(h.path(), "status", &[]))).unwrap();
        assert_eq!(status["account_identity"], "matches");
    }
}

#[test]
fn historical_lock_reports_incomplete_without_changing_coverage() {
    let h = home();
    let f = h.path().join("locked");
    fs::write(&f, "HTTP 422").unwrap();
    let out = run(
        h.path(),
        "sync",
        &[
            "--historical",
            "--from-date",
            "2020-01-01",
            "--to-date",
            "2020-01-31",
            "--response-file",
            f.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(4));
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "waiting_for_unlock");
    assert_eq!(result["completed_periods_this_run"], 0);
    assert_eq!(result["uncovered_periods"][0][0], "2020-01-01");
}

#[test]
fn offline_coverage_reports_a_gap_and_rejects_an_unverified_empty_period() {
    let h = home();
    let dir = h.path();
    let fixture = dir.join("response");
    for (a, b) in [
        ("2024-01-01", "2024-01-18"),
        ("2024-01-19", "2024-01-31"),
        ("2024-02-02", "2024-02-29"),
    ] {
        fs::write(&fixture,serde_json::json!({"accountStatement":{"info":{"accountId":"123","bankId":"2010","dateStart":a,"dateEnd":b},"transactionList":null}}).to_string()).unwrap();
        ok(run(
            dir,
            "sync",
            &[
                "--historical",
                "--from-date",
                a,
                "--to-date",
                b,
                "--response-file",
                fixture.to_str().unwrap(),
            ],
        ));
    }
    let file = dir.join("123.sqlite");
    let original = fs::read(&file).unwrap();
    let invoke = || run(dir, "coverage", &["--from-month", "2024-01"]);
    let out = ok(invoke());
    let data: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(data["months"][0]["movements"], "zero");
    assert_eq!(data["months"][0]["pdf_covered"], false);
    assert_eq!(data["months"][1]["movements"], "unknown");
    assert_eq!(ok(invoke()), out);
    assert_eq!(fs::read(&file).unwrap(), original);
    assert!(!dir.join("123").exists());
    let db = Connection::open(file).unwrap();
    db.execute("UPDATE periods SET count=1", []).unwrap();
    assert!(!invoke().status.success());
}

#[test]
fn daily_checks_the_plan_and_stops_on_sync_failure() {
    let h = home();
    let dir = h.path().join(".config/fio-fetcher");
    fs::create_dir_all(&dir).unwrap();
    let config = dir.join("daily.toml");
    let log = h.path().join("sync.log");
    let daily = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_fio-fetcher"))
            .env_clear()
            .env("HOME", h.path())
            .args(["daily", "--profile", "test"])
            .args(args)
            .output()
            .unwrap()
    };
    let write = |month: &str| {
        fs::write(
            &config,
            format!("[test]\nlog = {:?}\nfrom_month = '{month}'\n", log),
        )
        .unwrap();
        private(&config, 0o600);
    };
    write("2024-13");
    assert!(!daily(&[]).status.success());
    write("2024-10");
    let plan = daily(&["--dry-run"]);
    assert!(plan.status.success());
    assert!(
        String::from_utf8(plan.stdout)
            .unwrap()
            .contains("statements --profile test --from-month 2024-10")
    );
    assert!(!log.exists());
    assert!(!daily(&[]).status.success());
    let errors = fs::read_to_string(&log).unwrap();
    assert_eq!(errors.matches("Error:").count(), 1);
    assert!(!errors.contains("-ok-"));
    assert_eq!(
        fs::metadata(log).unwrap().permissions().mode() & 0o777,
        0o600
    );
}
