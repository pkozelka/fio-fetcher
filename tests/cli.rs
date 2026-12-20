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
        use std::fmt::Write;
        let stream = format!(
            "BT /F1 12 Tf 50 750 Td (Account: {account}/2010) Tj 0 -18 Td (Period: {period}) Tj ET\n"
        );
        let mut document = String::from("%PDF-1.4\n");
        let mut xref = String::from("xref\n0 6\n0000000000 65535 f \n");
        for (n,obj) in [
 "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
 "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
 "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".into(),
 "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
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
    #[test]
    fn monthly_originals() {
        let h = home();
        let dir = h.path();
        let catalog = dir.join("catalog.json");
        fs::write(&catalog,r#"{"account":"123","months":[{"month":"2023-10","number":8},{"month":"2024-01","unavailable":{"issuer_reference":"Synthetic A","confirmed_on":"2024-02-05"}},{"month":"2023-12","number":9}]}"#).unwrap();
        private(&catalog, 0o600);
        let path = dir.join("statement.pdf");
        let invoke = || {
            run(
                dir,
                "statements",
                &[
                    "--catalog",
                    catalog.to_str().unwrap(),
                    "--response-file",
                    path.to_str().unwrap(),
                ],
            )
        };
        let original = pdf("123", "01.12.2023 - 31.12.2023");
        fs::write(&path, &original).unwrap();
        assert!(ok(invoke()).contains("2023-12-01"));
        let db = Connection::open(dir.join("123.sqlite")).unwrap();
        let another_day = || db.execute("DELETE FROM statement_attempts", []).unwrap();
        assert_eq!(
            db.query_row("SELECT original FROM statements WHERE number=9", [], |r| {
                r.get::<_, Vec<u8>>(0)
            })
            .unwrap(),
            original
        );
        fs::remove_file(&path).unwrap();
        assert!(ok(invoke()).contains("false"));
        assert_eq!(another_day(), 1);
        for (data, status) in [
            (original, "unverified"),
            (pdf("999", "2023-10-01 - 2023-10-31"), "unverified"),
            (b"%PDF-1.4\ninvalid\n%%EOF".to_vec(), "malformed"),
            (b"<html>not available</html>".to_vec(), "malformed"),
        ] {
            fs::write(&path, data).unwrap();
            assert!(!invoke().status.success());
            assert_eq!(
                db.query_row(
                    "SELECT outcome FROM statement_attempts WHERE month='2023-10-01'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
                status
            );
            assert!(ok(invoke()).contains("false"));
            assert_eq!(another_day(), 1);
        }
        fs::write(&path, pdf("123", "2023-10-01 - 2023-10-31")).unwrap();
        ok(invoke());
        assert_eq!(another_day(), 1);
        assert!(ok(invoke()).contains("false"));
        assert_eq!(
            db.query_row("SELECT count(*) FROM statements", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM statement_unavailable", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn account_alias_cannot_bypass_lock_or_daily_budget() {
        let h = home();
        let dir = h.path();
        let lock_path = dir.join("123.lock");
        let lock = fs::File::create(&lock_path).unwrap();
        private(&lock_path, 0o600);
        lock.lock().unwrap();
        let catalog = dir.join("catalog.json");
        fs::write(&catalog, r#"{"account":"00123","months":[]}"#).unwrap();
        private(&catalog, 0o600);
        let invoke = || {
            Command::new(env!("CARGO_BIN_EXE_fio-fetcher"))
                .env_clear()
                .env("HOME", dir)
                .args(["statements", "--account", "00123", "--catalog"])
                .arg(&catalog)
                .arg("--data-dir")
                .arg(dir)
                .args(["--response-file", "unused"])
                .output()
                .unwrap()
        };
        assert!(!invoke().status.success());
        drop(lock);
        ok(invoke());
        assert!(dir.join("00123.sqlite").exists());
        fs::write(&catalog, r#"{"account":"123","months":[]}"#).unwrap();
        assert!(
            !run(
                dir,
                "statements",
                &[
                    "--catalog",
                    catalog.to_str().unwrap(),
                    "--response-file",
                    "unused"
                ]
            )
            .status
            .success()
        );
        assert!(!dir.join("123.sqlite").exists());
    }

    #[test]
    fn no_negative_cache_from_errors() {
        let h = home();
        let dir = h.path();
        let catalog = dir.join("catalog.json");
        let invoke = || {
            run(
                dir,
                "statements",
                &[
                    "--catalog",
                    catalog.to_str().unwrap(),
                    "--response-file",
                    dir.join("absent").to_str().unwrap(),
                ],
            )
        };
        for absence in [
            r#""HTTP 404""#,
            r#"{"issuer_reference":" ","confirmed_on":"2024-01-03"}"#,
            r#"{"issuer_reference":"synthetic","confirmed_on":"2023-12-10"}"#,
        ] {
            fs::write(
            &catalog,
            format!(
                r#"{{"account":"123","months":[{{"month":"2023-12","unavailable":{absence}}}]}}"#
            ),
        )
        .unwrap();
            private(&catalog, 0o600);
            assert!(!invoke().status.success());
        }
        fs::write(
            &catalog,
            r#"{"account":"123","months":[{"month":"2023-12","number":9}]}"#,
        )
        .unwrap();
        assert!(!invoke().status.success());
        assert!(ok(invoke()).contains("false"));
        let db = Connection::open(dir.join("123.sqlite")).unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM statement_unavailable", [], |r| r
                .get::<_, u32>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            db.query_row("SELECT outcome FROM statement_attempts", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "transient"
        );
    }
}
