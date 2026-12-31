//! Synthetic, offline payment CLI checks. Never use a real profile or credential.
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};
use tempfile::TempDir;

fn fixture() -> TempDir {
    let h = tempfile::tempdir().unwrap();
    fs::set_permissions(h.path(), fs::Permissions::from_mode(0o700)).unwrap();
    private(
        &h,
        "archive.toml",
        b"[accounts.demo]\naccount_id='1000000005'\ndata_dir='.'\ntoken_file='missing'\n",
    );
    h
}
fn private(h: &TempDir, name: &str, data: &[u8]) {
    let f = h.path().join(name);
    fs::write(&f, data).unwrap();
    fs::set_permissions(f, fs::Permissions::from_mode(0o600)).unwrap();
}
fn cmd(h: &TempDir) -> Command {
    command(h, "payment")
}
fn json_cmd(h: &TempDir) -> Command {
    command(h, "payment-json")
}
fn command(h: &TempDir, name: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_fio-fetcher"));
    c.current_dir(h.path())
        .env_clear()
        .env("HOME", h.path())
        .args([name, "--profile", "demo", "--config", "archive.toml"]);
    c
}
fn order() -> Value {
    json!({"account_to":"107-1000000013","bank_code":"0800","amount":"0.10","date":"2099-12-01","currency":"CZK","vs":"00012","message":"Žluťoučký <&>"})
}
fn input(h: &TempDir, orders: Value) {
    private(
        h,
        "in.json",
        json!({"account_from":"1000000005","orders":orders})
            .to_string()
            .as_bytes(),
    );
}
#[test]
fn noninteractive_single_dry_preview() {
    let h = fixture();
    let out = cmd(&h)
        .arg("--dry")
        .args([
            "--to",
            "107-1000000013/0800",
            "--amount",
            "10,5",
            "--vs",
            "00012",
            "--message",
            "Test",
            "--export-xml",
            "review.xml",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["status"], "preview");
    assert_eq!(summary["total_czk"], "10.50");
    let xml = fs::read_to_string(h.path().join("review.xml")).unwrap();
    assert!(xml.contains("<vs>00012</vs>") && xml.contains("<paymentType>431001</paymentType>"));
    assert_eq!(fs::read_dir(h.path()).unwrap().count(), 2);
}
#[test]
fn private_batch_is_exact_and_never_overwrites() {
    let h = fixture();
    let a = order();
    let mut b = a.clone();
    b["amount"] = json!("0.20");
    input(&h, json!([a, b]));
    let mut c = json_cmd(&h);
    c.args(["--dry", "--input", "in.json", "--export-xml", "review.xml"]);
    let r = c.output().unwrap();
    assert!(r.status.success());
    let v: Value = serde_json::from_slice(&r.stdout).unwrap();
    assert_eq!(v["count"], 2);
    assert_eq!(v["total_czk"], "0.30");
    let path = h.path().join("review.xml");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("Žluťoučký &lt;&amp;&gt;"));
    assert_eq!(text.matches("<DomesticTransaction>").count(), 2);
    assert!(!c.output().unwrap().status.success());
    assert_eq!(fs::read_to_string(path).unwrap(), text);
}
#[test]
fn refuse_bad_orders_without_echoing_input() {
    let h = fixture();
    let mut bad = vec![json!([]), json!([order(), order()])];
    for (key, value) in [
        ("amount", "0"),
        ("amount", "-1"),
        ("amount", "1.234"),
        ("amount", "NaN"),
        ("amount", "1e3"),
        ("account_to", "1000000014"),
        ("currency", "EUR"),
        ("bank_code", "100"),
        ("ks", "12345"),
        ("ss", "abc"),
        ("vs", "12345678901"),
        ("date", "2000-01-01"),
        ("date", "2099-02-29"),
        ("message", "a\nb"),
        ("paymentType", "431022"),
    ] {
        let mut o = order();
        o[key] = json!(value);
        bad.push(o);
    }
    for v in bad {
        input(&h, v);
        let r = json_cmd(&h)
            .args(["--dry", "--input", "in.json"])
            .output()
            .unwrap();
        assert!(!r.status.success());
        assert!(r.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&r.stderr).contains("1000000013"));
    }
}

#[test]
fn submission_checks_optional_digest_and_separate_credential() {
    let h = fixture();
    input(&h, order());
    let preview = json_cmd(&h)
        .args(["--dry", "--input", "in.json"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&preview.stdout).unwrap();
    let hash = v["xml_sha256"].as_str().unwrap();
    let mut c = json_cmd(&h);
    c.args(["--payment-token-file", "missing", "--input", "in.json"]);
    let mut other = order();
    other["amount"] = json!("0.11");
    input(&h, other);
    c.args(["--confirm-sha256", hash]);
    let out = c.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("SHA-256"));
    input(&h, order());
    private(&h, "missing", b"not-a-token");
    let out = c.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("Invalid payment credential"));
    assert!(!h.path().join("1000000005.payments.sqlite").exists());
}

#[test]
fn validate_source_file_and_canonical_duplicate() {
    let h = fixture();
    let mut c = json_cmd(&h);
    c.args(["--dry", "--input", "in.json"]);
    input(&h, order());
    let path = h.path().join("in.json");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!c.output().unwrap().status.success());
    private(
        &h,
        "in.json",
        json!({"account_from":"1000000021","orders":order()})
            .to_string()
            .as_bytes(),
    );
    assert!(!c.output().unwrap().status.success());
    let mut repeated = order();
    repeated["amount"] = json!("0.1");
    repeated["account_to"] = json!("000107-1000000013");
    input(&h, json!([order(), repeated]));
    assert!(!c.output().unwrap().status.success());
    fs::rename(&path, h.path().join("actual")).unwrap();
    std::os::unix::fs::symlink("actual", path).unwrap();
    assert!(!c.output().unwrap().status.success());
}

#[test]
fn single_flags_match_json_and_submit_without_terminal() {
    let h = fixture();
    input(&h, order());
    let flags = [
        "--to",
        "107-1000000013/0800",
        "--amount",
        "0.10",
        "--date",
        "2099-12-01",
        "--vs",
        "00012",
        "--message",
        "Žluťoučký <&>",
    ];
    let preview = |args: &[&str]| -> Value {
        let r = (if args[0] == "--input" {
            json_cmd(&h)
        } else {
            cmd(&h)
        })
        .arg("--dry")
        .args(args)
        .output()
        .unwrap();
        assert!(r.status.success());
        serde_json::from_slice(&r.stdout).unwrap()
    };
    assert_eq!(
        preview(&flags)["xml_sha256"],
        preview(&["--input", "in.json"])["xml_sha256"]
    );
    for args in [
        vec![],
        vec!["--amount", "10"],
        vec!["--to", "1000000013/0800"],
        vec!["--input", "in.json", "--vs", "1"],
    ] {
        assert_eq!(cmd(&h).args(args).output().unwrap().status.code(), Some(2));
    }
    private(&h, "dummy", b"invalid");
    let r = cmd(&h)
        .args(flags)
        .args(["--payment-token-file", "dummy"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&r.stderr).contains("Invalid payment credential"));
}

#[test]
fn json_stdin_is_noninteractive_and_dry_is_explicit() {
    use std::io::Write;
    let h = fixture();
    let invoke = |args: &[&str], raw: &[u8]| {
        let mut p = json_cmd(&h)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        p.stdin.take().unwrap().write_all(raw).unwrap();
        p.wait_with_output().unwrap()
    };
    let raw = include_bytes!("../examples/payment-batch.json");
    let r = invoke(&["--dry"], raw);
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let v: Value = serde_json::from_slice(&r.stdout).unwrap();
    assert_eq!(v["count"], 2);
    assert_eq!(v["total_czk"], "292.50");
    let single = json!({"account_from":"1000000005","orders":order()}).to_string();
    assert!(
        invoke(&["--dry", "--input", "-"], single.as_bytes())
            .status
            .success()
    );
    assert!(!invoke(&["--dry"], b"{}").status.success());
    private(&h, "dummy", b"invalid");
    let r = invoke(&["--payment-token-file", "dummy"], raw);
    assert!(String::from_utf8_lossy(&r.stderr).contains("Invalid payment credential"));
    assert!(!json_cmd(&h).output().unwrap().status.success());
    assert!(
        invoke(&["--dry", "--payment-token-file", "dummy"], raw)
            .status
            .success()
    );
    assert!(!h.path().join("1000000005.payments.sqlite").exists());
}

#[test]
fn profile_supplies_source_and_preserves_distinct_order_fields() {
    let h = fixture();
    private(&h, "in.json", include_bytes!("../examples/payment.json"));
    let out = json_cmd(&h)
        .args(["--dry", "--input", "in.json", "--export-xml", "order.xml"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let xml = fs::read_to_string(h.path().join("order.xml")).unwrap();
    for field in [
        "<accountFrom>1000000005</accountFrom>",
        "<ss>0007</ss>",
        "<messageForRecipient>Test &amp; review</messageForRecipient>",
        "<comment>Internal reference</comment>",
    ] {
        assert!(xml.contains(field));
    }
    let cli = cmd(&h)
        .args([
            "--dry",
            "--to",
            "107-1000000013/0800",
            "--amount",
            "250.50",
            "--date",
            "2099-12-01",
            "--vs",
            "00012",
            "--ss",
            "0007",
            "--message",
            "Test & review",
            "--comment",
            "Internal reference",
        ])
        .output()
        .unwrap();
    assert!(cli.status.success());
    let digest = |raw: &[u8]| serde_json::from_slice::<Value>(raw).unwrap()["xml_sha256"].clone();
    assert_eq!(digest(&cli.stdout), digest(&out.stdout));
    for invalid in [Value::Null, json!(""), json!("1000000021")] {
        private(
            &h,
            "in.json",
            json!({"account_from":invalid,"orders":order()})
                .to_string()
                .as_bytes(),
        );
        assert!(
            !json_cmd(&h)
                .args(["--dry", "--input", "in.json"])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}

#[test]
fn external_id_prefix_is_exact_and_unicode_safe() {
    let h = fixture();
    let note = "ž".repeat(150);
    let r = cmd(&h)
        .args([
            "--dry",
            "--to",
            "1000000013/0800",
            "--amount",
            "1",
            "--external-id",
            "REF&1",
            "--comment",
            &note,
            "--message",
            "Separate",
            "--export-xml",
            "one.xml",
        ])
        .output()
        .unwrap();
    assert!(r.status.success());
    let xml = fs::read_to_string(h.path().join("one.xml")).unwrap();
    assert!(xml.contains(&format!(
        "<comment>REF&amp;1 :: {}</comment>",
        "ž".repeat(131)
    )));
    assert!(xml.contains("<messageForRecipient>Separate</messageForRecipient>"));
    let mut a = order();
    a["external_id"] = json!("ID1");
    let mut b = order();
    b["external_id"] = json!("ID2");
    b["comment"] = json!("note");
    input(&h, json!([a, b]));
    let r = json_cmd(&h)
        .args(["--dry", "--input", "in.json", "--export-xml", "two.xml"])
        .output()
        .unwrap();
    assert!(r.status.success());
    let xml = fs::read_to_string(h.path().join("two.xml")).unwrap();
    assert!(
        xml.contains("<comment>ID1</comment>") && xml.contains("<comment>ID2 :: note</comment>")
    );
    b["external_id"] = json!("ID1");
    input(&h, json!([a, b]));
    assert!(
        !json_cmd(&h)
            .args(["--dry", "--input", "in.json"])
            .output()
            .unwrap()
            .status
            .success()
    );
    for id in ["".to_string(), "x".repeat(141), " trailing ".to_string()] {
        a["external_id"] = json!(id);
        input(&h, a.clone());
        assert!(
            !json_cmd(&h)
                .args(["--dry", "--input", "in.json"])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}

#[test]
fn payment_settings_are_separate_and_account_bound() {
    let h = fixture();
    input(&h, order());
    let invoke = || json_cmd(&h).args(["--input", "in.json"]).output().unwrap();
    assert!(String::from_utf8_lossy(&invoke().stderr).contains("payments.toml"));
    private(&h, "dummy", b"invalid");
    for (account, error) in [
        ("1000000021", "account mismatch"),
        ("1000000005", "Invalid payment credential"),
    ] {
        private(
            &h,
            "payments.toml",
            format!("[accounts.demo]\naccount_id='{account}'\npayment_token_file='dummy'\n")
                .as_bytes(),
        );
        assert!(String::from_utf8_lossy(&invoke().stderr).contains(error));
        assert!(
            json_cmd(&h)
                .args(["--dry", "--input", "in.json"])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}
