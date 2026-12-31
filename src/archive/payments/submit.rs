//! Only this module can upload. Persist a reservation before handing bytes to
//! the transport. A crash or uncertain reply deliberately keeps the reservation.
use super::*;
use reqwest::{
    blocking::{Client, multipart},
    redirect::Policy,
    retry,
};
use rusqlite::{OptionalExtension, TransactionBehavior};
use std::time::Duration;

const IMPORT: &str = "https://fioapi.fio.cz/v1/rest/import/";
const UNKNOWN: &str =
    "Submission unconfirmed. Check Fio orders awaiting signature before any retry.";

#[derive(Debug, PartialEq)]
struct Reply {
    status: &'static str,
    code: u16,
    ids: Vec<String>,
    replayed: bool,
}

fn parse(raw: &[u8]) -> Option<Reply> {
    let doc = roxmltree::Document::parse(std::str::from_utf8(raw).ok()?).ok()?;
    let root = doc.root_element();
    if !root.has_tag_name("responseImport") {
        return None;
    }
    let mut results = root.children().filter(|n| n.has_tag_name("result"));
    let result = results.next()?;
    if results.next().is_some() {
        return None;
    }
    let mut ids = vec![];
    let (mut code, mut status) = (None, None);
    for node in result.children().filter(|n| n.is_element()) {
        if node.children().any(|child| child.is_element()) && !node.has_tag_name("sums") {
            return None;
        }
        let text = || node.text().map(str::trim);
        match node.tag_name().name() {
            "errorCode" if code.is_none() => code = Some(text()?.parse::<u16>().ok()?),
            "status" if status.is_none() => status = Some(text()?),
            "idInstruction" if digits(text()?, 40) => ids.push(text()?.to_owned()),
            "message" | "sums" => (),
            _ => return None,
        }
    }
    let code = code?;
    if matches!(status, Some("ok" | "warning"))
        && root
            .descendants()
            .any(|n| matches!(n.attribute("status"), Some("error" | "fatal")))
    {
        return None;
    }
    let status = match (code, status?) {
        (0, "ok") => "awaiting_signature",
        (2, "warning") => "awaiting_signature_with_warning",
        (1 | 11..=14, "error" | "fatal") => "rejected",
        _ => return None,
    };
    Some(Reply {
        status,
        code,
        ids,
        replayed: false,
    })
}

fn request(client: &Client, token: String, xml: &str) -> Result<reqwest::blocking::Request> {
    let part = multipart::Part::bytes(xml.as_bytes().to_vec())
        .file_name("orders.xml")
        .mime_str("application/xml")?;
    let form = multipart::Form::new()
        .text("token", token)
        .text("type", "xml")
        .text("lng", "cs")
        .part("file", part);
    Ok(client.post(IMPORT).multipart(form).build()?)
}

fn upload(client: Client, token: String, xml: &str) -> Result<Vec<u8>> {
    let response = client.execute(request(&client, token, xml)?)?;
    ensure!(response.status() == reqwest::StatusCode::OK, UNKNOWN);
    bank::read_limited(response, 2_000_000)
}

enum Reservation {
    New(i64),
    Existing(Reply),
}

fn reserve(db: &mut Connection, batch: &Batch, digest: &str, now: i64) -> Result<Reservation> {
    db.execute_batch(
        "PRAGMA synchronous=FULL;
        CREATE TABLE IF NOT EXISTS requests (
            id INTEGER PRIMARY KEY, digest TEXT NOT NULL, started INTEGER NOT NULL,
            status TEXT NOT NULL, code INTEGER, instructions TEXT,
            source TEXT NOT NULL, xml_md5 TEXT NOT NULL, xml_bytes INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS orders (
            fingerprint TEXT PRIMARY KEY, request INTEGER NOT NULL REFERENCES requests(id));
        CREATE TABLE IF NOT EXISTS external_orders (
            external_id TEXT NOT NULL, fingerprint TEXT NOT NULL,
            request INTEGER NOT NULL REFERENCES requests(id), active INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY(request, external_id));
        CREATE UNIQUE INDEX IF NOT EXISTS active_external_id ON external_orders(external_id) WHERE active=1;",
    )?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Resolve replays before the rate check. A mixed batch must never be split.
    let mut previous = BTreeSet::new();
    let mut matched = 0;
    for (key, fingerprint) in &batch.external {
        let row: Option<(String, i64)> = tx
            .query_row(
                "SELECT fingerprint,request FROM external_orders WHERE external_id=? AND active=1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((stored, request)) = row {
            ensure!(
                stored == *fingerprint,
                "External ID conflicts with a different payment"
            );
            previous.insert(request);
            matched += 1;
        }
    }
    if let Some(id) = previous.first() {
        let size: usize =
            tx.query_row("SELECT count(*) FROM orders WHERE request=?", [id], |r| {
                r.get(0)
            })?;
        ensure!(
            previous.len() == 1 && matched == batch.ids.len() && size == matched,
            "Partial overlap with a previous submission; nothing sent"
        );
        let (state, code, ids): (String, Option<u16>, Option<String>) = tx.query_row(
            "SELECT status,code,instructions FROM requests WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let status = match state.as_str() {
            "awaiting_signature" => "awaiting_signature",
            "awaiting_signature_with_warning" => "awaiting_signature_with_warning",
            _ => anyhow::bail!(UNKNOWN),
        };
        return Ok(Reservation::Existing(Reply {
            status,
            code: code.context(UNKNOWN)?,
            ids: ids
                .context(UNKNOWN)?
                .split_terminator(',')
                .map(String::from)
                .collect(),
            replayed: true,
        }));
    }
    let last: Option<i64> = tx.query_row("SELECT max(started) FROM requests", [], |r| r.get(0))?;
    if let Some(t) = last {
        ensure!(
            now.saturating_sub(t) >= 31_000,
            "Wait at least 31 seconds between imports"
        );
    }
    tx.execute(
        "INSERT INTO requests(digest,started,status,source,xml_md5,xml_bytes) VALUES(?,?,'unconfirmed',?,?,?)",
        params![digest, now, batch.source.to_string(), format!("{:x}",md5::compute(batch.xml.as_bytes())),batch.xml.len()],
    )?;
    let id = tx.last_insert_rowid();
    for key in &batch.ids {
        ensure!(
            tx.execute("INSERT OR IGNORE INTO orders VALUES(?,?)", params![key, id])? == 1,
            "An order is already reserved or submitted. Check Fio before proceeding"
        );
    }
    for (external_id, fingerprint) in &batch.external {
        tx.execute(
            "INSERT INTO external_orders(external_id,fingerprint,request) VALUES(?,?,?)",
            params![external_id, fingerprint, id],
        )?;
    }
    tx.commit()?;
    Ok(Reservation::New(id))
}

fn dispatch(
    db: &mut Connection,
    batch: &Batch,
    now: i64,
    send: impl FnOnce(&str) -> Result<Vec<u8>>,
) -> Result<Reply> {
    let id = match reserve(db, batch, &sha(batch.xml.as_bytes()), now)? {
        Reservation::Existing(reply) => return Ok(reply),
        Reservation::New(id) => id,
    };
    let raw = send(&batch.xml).map_err(|_| anyhow::anyhow!(UNKNOWN))?;
    let reply = parse(&raw).context(UNKNOWN)?;
    let mut record = || -> Result<()> {
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE requests SET status=?,code=?,instructions=? WHERE id=?",
            params![reply.status, reply.code, reply.ids.join(","), id],
        )?;
        if reply.status == "rejected" {
            tx.execute("UPDATE external_orders SET active=0 WHERE request=?", [id])?;
            tx.execute("DELETE FROM orders WHERE request=?", [id])?;
        }
        tx.commit()?;
        Ok(())
    };
    record().map_err(|_| anyhow::anyhow!(UNKNOWN))?;
    Ok(reply)
}

pub(super) fn submit(
    local: &Local,
    read_token: Option<&Path>,
    path: &Path,
    batch: &Batch,
    today: Date,
    summary: &mut Value,
) -> Result<()> {
    local.validate()?;
    ensure!(today == bank::today()?, "Date changed; review again");
    let bytes = read_private(path, 256)?;
    let token = std::str::from_utf8(&bytes)
        .context("Invalid payment credential")?
        .trim();
    ensure!(
        token.len() == 64 && token.bytes().all(|b| b.is_ascii_alphanumeric()),
        "Invalid payment credential"
    );
    if let Some(other) = read_token {
        ensure!(
            path.canonicalize()? != other.canonicalize()? && token != bank::token(other)?,
            "Use a separate payment token"
        );
    }
    let client = Client::builder()
        .no_proxy()
        .https_only(true)
        .redirect(Policy::none())
        .retry(retry::never())
        .timeout(Duration::from_secs(40))
        .build()?;
    let file = local.data_dir.join(format!(
        "{}.payments.sqlite",
        local.account.trim_start_matches('0')
    ));
    let guard = private_file(&file, true)?;
    guard.try_lock().context("Payment submission busy")?;
    let mut db = Connection::open_with_flags(
        file,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let reply = dispatch(
        &mut db,
        batch,
        chrono::Utc::now().timestamp_millis(),
        |xml| upload(client, token.to_owned(), xml),
    )?;
    summary["replayed"] = reply.replayed.into();
    summary["status"] = reply.status.into();
    summary["code"] = reply.code.into();
    summary["instruction_ids"] = serde_json::json!(reply.ids);
    println!("{summary}");
    ensure!(reply.status != "rejected", "Fio rejected the import");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn response(code: u16, status: &str) -> Vec<u8> {
        format!("<responseImport><result><errorCode>{code}</errorCode><idInstruction>123</idInstruction><idInstruction>456</idInstruction><status>{status}</status><message>private</message></result></responseImport>").into_bytes()
    }

    fn sample(items: &[&str]) -> Batch {
        Batch {
            external: BTreeMap::new(),
            ids: items.iter().map(|s| sha(s.as_bytes())).collect(),
            xml: items.join(""),
            total: 1,
            source: Value::Null,
        }
    }

    #[test]
    fn inspect_multipart_without_sending() {
        let client = Client::builder().no_proxy().build().unwrap();
        let mut req = request(&client, "dummy".into(), "<Import/>").unwrap();
        assert_eq!(req.url().as_str(), IMPORT);
        assert_eq!(req.method(), reqwest::Method::POST);
        let body = std::str::from_utf8(req.body_mut().as_mut().unwrap().buffer().unwrap()).unwrap();
        for piece in [
            "name=\"token\"\r\n\r\ndummy",
            "name=\"type\"\r\n\r\nxml",
            "name=\"file\"; filename=\"orders.xml\"",
            "<Import/>",
        ] {
            assert!(body.contains(piece));
        }
    }

    #[test]
    fn warnings_are_accepted_and_replays_blocked_even_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.sqlite");
        let mut db = Connection::open(&file).unwrap();
        let batch = sample(&["first", "second"]);
        let receipt = dispatch(&mut db, &batch, 0, |xml| {
            assert_eq!(xml, "firstsecond");
            Ok(response(2, "warning"))
        })
        .unwrap();
        assert_eq!(receipt.status, "awaiting_signature_with_warning");
        assert_eq!(receipt.ids, ["123", "456"]);
        drop(db);
        let mut db = Connection::open(&file).unwrap();
        for items in [&["second", "first"][..], &["first"], &["third", "second"]] {
            assert!(
                dispatch(&mut db, &sample(items), 31000, |_| panic!("duplicate sent")).is_err()
            );
        }
        let ok = dispatch(&mut db, &sample(&["third"]), 31000, |_| {
            Ok(response(0, "ok"))
        })
        .unwrap();
        assert_eq!(ok.status, "awaiting_signature");
    }

    #[test]
    fn ambiguous_failures_keep_the_reservation_and_hide_diagnostics() {
        for raw in [
            None,
            Some(b"private".to_vec()),
            Some(response(0, "error")),
            Some(response(2, "ok")),
            Some(response(1, "warning")),
        ] {
            let mut db = Connection::open_in_memory().unwrap();
            let batch = sample(&["first"]);
            let err = dispatch(&mut db, &batch, 0, |_| raw.context("private")).unwrap_err();
            assert_eq!(err.to_string(), UNKNOWN);
            assert!(dispatch(&mut db, &batch, 60000, |_| panic!("retry")).is_err());
        }
    }

    #[test]
    fn definite_rejection_releases_orders_but_honors_spacing() {
        let mut db = Connection::open_in_memory().unwrap();
        let batch = sample(&["first"]);
        let r = dispatch(&mut db, &batch, 0, |_| Ok(response(1, "error"))).unwrap();
        assert_eq!(r.status, "rejected");
        assert!(dispatch(&mut db, &batch, 30999, |_| panic!("too early")).is_err());
        assert!(dispatch(&mut db, &batch, 31000, |_| Ok(response(0, "ok"))).is_ok());
    }

    #[test]
    fn external_replay_conflict_and_partial_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let mut db = Connection::open(&path).unwrap();
        let mut batch = sample(&["one", "two"]);
        batch.external.insert("A".into(), sha(b"one"));
        batch.external.insert("B".into(), sha(b"two"));
        let first = dispatch(&mut db, &batch, 0, |_| Ok(response(2, "warning"))).unwrap();
        drop(db);
        let mut db = Connection::open(path).unwrap();
        let retry = dispatch(&mut db, &batch, 1, |_| panic!("replay sent")).unwrap();
        assert!(retry.replayed);
        assert_eq!(retry.ids, first.ids);
        assert_eq!(retry.status, first.status);
        let mut overlap = sample(&["one", "three"]);
        overlap.external.insert("A".into(), sha(b"one"));
        assert!(dispatch(&mut db, &overlap, 32000, |_| panic!()).is_err());
        overlap.external.insert("A".into(), sha(b"three"));
        assert!(
            dispatch(&mut db, &overlap, 32000, |_| panic!())
                .unwrap_err()
                .to_string()
                .contains("conflicts")
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM requests", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn single_external_id_released_only_after_rejection() {
        let mut db = Connection::open_in_memory().unwrap();
        let mut one = sample(&["one"]);
        one.external.insert("A".into(), sha(b"one"));
        dispatch(&mut db, &one, 0, |_| Ok(response(1, "error"))).unwrap();
        assert!(dispatch(&mut db, &one, 31000, |_| anyhow::bail!("timeout")).is_err());
        assert_eq!(
            dispatch(&mut db, &one, 62000, |_| panic!())
                .unwrap_err()
                .to_string(),
            UNKNOWN
        );
        let mut other = Connection::open_in_memory().unwrap();
        dispatch(&mut other, &one, 0, |_| Ok(response(0, "ok"))).unwrap();
        assert!(
            dispatch(&mut other, &one, 1, |_| panic!())
                .unwrap()
                .replayed
        );
    }
}
