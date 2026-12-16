#!/usr/bin/env python3
"""Read-only, resumable Fio API transaction archive (Python standard library)."""
import argparse
from datetime import date, datetime, timedelta
from decimal import Decimal, InvalidOperation
import fcntl
import json
import os
from pathlib import Path
import re
import sqlite3
import sys
import tempfile
import time
import urllib.error
import urllib.request
from zoneinfo import ZoneInfo

ORIGIN = "https://fioapi.fio.cz/v1/rest"
DAY = timedelta(days=1)
ACCESS_LOOKBACK = 89
PERIOD_DAYS = 90
MAX_PAYLOAD = 128 * 1024 * 1024
PRAGUE = ZoneInfo("Europe/Prague")


class Failure(Exception):
    pass


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def number(value):
    if type(value) is int or (isinstance(value, str) and re.fullmatch(r"[0-9]+", value)):
        n = int(value)
        if 0 < n <= 2**63 - 1:
            return n
    raise Failure("Invalid transaction ID in response")


def bank_date(value):
    if isinstance(value, str) and re.fullmatch(r"\d{4}-\d\d-\d\d(?:[+-]\d\d:?\d\d)?", value):
        try:
            return date.fromisoformat(value[:10])
        except ValueError:
            pass
    raise Failure("Invalid date in bank response")


def decode(body, account, start, end):
    """Reject the entire window on absent/malformed data, never silently skip."""
    def money(value):
        if type(value) not in (str, int, Decimal):
            raise Failure("Invalid transaction amount")
        try:
            result = Decimal(value)
        except InvalidOperation:
            raise Failure("Invalid transaction amount") from None
        if not result.is_finite():
            raise Failure("Invalid transaction amount")
        return str(result)

    try:
        stmt = json.loads(body, parse_float=Decimal)["accountStatement"]
        info = stmt["info"]
        if str(info["accountId"]).lstrip("0") != account.lstrip("0") or str(info["bankId"]) != "2010":
            raise Failure("Bank response is for a different account")
        actual_start, actual_end = bank_date(info["dateStart"]), bank_date(info["dateEnd"])
        if (actual_start, actual_end) != (start, end):
            raise Failure("Bank did not confirm the entire requested date range")
        items = stmt["transactionList"]
        if items is None:
            rows = []
        else:
            rows = items["transaction"]
        if not isinstance(rows, list):
            raise Failure("Invalid transaction list")
        records = {}
        for row in rows:
            row_id = number(row["column22"]["value"])
            day = bank_date(row["column0"]["value"])
            if not start <= day <= end:
                raise Failure("Transaction is outside the requested period")
            amount = money(row["column1"]["value"])
            # Fio API: column14 is currency; column2 is the optional counterparty account.
            currency = row["column14"]["value"]
            if not isinstance(currency, str) or not re.fullmatch(r"[A-Z]{3}", currency):
                raise Failure("Missing or invalid transaction currency")
            if row_id in records:
                raise Failure("Duplicate transaction ID returned within one period")
            event = {"id":row_id,"date":day.isoformat(),"amount":amount,"currency":currency,"fields":row}
            records[row_id] = (day.isoformat(), json.dumps(event,ensure_ascii=False,default=str))
    except (ValueError, KeyError, TypeError, UnicodeError, RecursionError):
        raise Failure("Incomplete or invalid bank JSON response; period not covered") from None
    return records


def plan(start, end, today, covered, historical, replay):
    default_floor = today - timedelta(days=ACCESS_LOOKBACK)
    active_start = start if historical else max(start, default_floor)
    active_end = min(end, today)
    wants = []
    for day in (active_start + timedelta(days=i) for i in range(max(0,(active_end-active_start).days+1))):
        recent = not historical and replay>0 and day >= today-timedelta(days=replay-1)
        if recent or not any(a <= day <= b for a,b in covered):
            if wants and wants[-1][1]+DAY==day and (day-wants[-1][0]).days<PERIOD_DAYS:
                wants[-1]=(wants[-1][0],day)
            else:
                wants.append((day,day))
    return wants


def open_archive(out,account):
    if out.is_symlink() or not out.is_dir():
        raise Failure("Create the private data directory first")
    st=out.stat()
    if st.st_uid!=os.getuid() or st.st_mode & 0o077:
        raise Failure("Data directory must be owner-only (0700)")
    db_path=out/(account+".sqlite")
    try:
        os.close(os.open(db_path,os.O_WRONLY|os.O_CREAT|os.O_EXCL|os.O_NOFOLLOW,0o600))
    except FileExistsError:
        st=db_path.lstat()
        if db_path.is_symlink() or not db_path.is_file() or st.st_uid!=os.getuid() or st.st_mode & 0o077:
            raise Failure("Archive is not a private regular file")
    db=sqlite3.connect(db_path,timeout=10)
    db.executescript("""
      PRAGMA synchronous=FULL;
      CREATE TABLE IF NOT EXISTS periods(
        start TEXT NOT NULL,end TEXT NOT NULL, raw BLOB NOT NULL,
        observed_utc INTEGER NOT NULL, count INTEGER NOT NULL, PRIMARY KEY(start,end)
      );
      CREATE TABLE IF NOT EXISTS transactions(id INTEGER PRIMARY KEY,day TEXT NOT NULL,json TEXT NOT NULL);
      CREATE TABLE IF NOT EXISTS state(key TEXT PRIMARY KEY,value TEXT NOT NULL);
    """)
    return db


def archive(db,start,end,raw,records):
    """Verify response before this operation; commit raw data, rows, and coverage together."""
    with db:
        prior={i for (i,) in db.execute("SELECT id FROM transactions WHERE day BETWEEN ? AND ?",(str(start),str(end)))}
        if prior.difference(records):
            raise Failure("Previously archived ID missing from this window; archive preserved")
        db.executemany("""INSERT INTO transactions VALUES (?,?,?)
              ON CONFLICT(id) DO UPDATE SET day=excluded.day,json=excluded.json
              WHERE day!=excluded.day OR json!=excluded.json""",
              ((i,d,v) for i,(d,v) in records.items()))
        db.execute("""INSERT INTO periods VALUES (?,?,?,?,?)
              ON CONFLICT(start,end) DO UPDATE SET raw=excluded.raw,observed_utc=excluded.observed_utc,count=excluded.count""",
              (start.isoformat(),end.isoformat(),raw,int(time.time()),len(records)))


def bank_fetch(token,start,end,opener=None):
    if opener is None:
        opener=urllib.request.build_opener(urllib.request.ProxyHandler({}),NoRedirect())
    req=urllib.request.Request(f"{ORIGIN}/periods/{token}/{start}/{end}/transactions.json",
                              method="GET",headers={"Accept":"application/json"})
    try:
        with opener.open(req,timeout=40) as response:
            payload=response.read(MAX_PAYLOAD+1)
    except urllib.error.HTTPError as e:
        status=e.code
        e.close()
        if status==422:
            raise Failure("HTTP 422: historical access is locked or the period is unavailable") from None
        raise Failure(f"Bank returned HTTP {status}; period remains pending") from None
    except (OSError,ValueError,TimeoutError):
        raise Failure("Network error; period remains pending") from None
    if len(payload)>MAX_PAYLOAD:
        raise Failure("Bank response exceeds size limit; period remains pending")
    return payload


def token_from(path):
    if path.is_symlink() or not path.is_file() or path.stat().st_uid!=os.getuid():
        raise Failure("Expected an owner-held token file")
    if path.stat().st_mode & 0o077 and not any(
       d.stat().st_uid==os.getuid() and not d.stat().st_mode & 0o077 for d in path.resolve().parents):
        raise Failure("Token must be in an owner-only file or directory")
    token=path.read_text().strip()
    if not re.fullmatch(r"[A-Za-z0-9]{64}",token):
        raise Failure("Token file must contain one 64-character Fio API token")
    return token


def run(a, *, today=None, fetch=bank_fetch, wait=time.sleep, clock=time.time):
    today=today or datetime.now(PRAGUE).date()
    if not re.fullmatch(r"[0-9]{1,10}",a.account):
        raise Failure("Supply the Fio account number without bank code")
    if not 0<=a.replay_days<=PERIOD_DAYS:
        raise Failure("Invalid replay length")
    end=a.to_date or today
    if end>today or (a.historical and a.from_date is None):
        raise Failure("Historical backfill needs an explicit start; future dates are not accepted")
    lock_path=a.data_dir/(a.account+".lock")
    if lock_path.is_symlink():
        raise Failure("Unsafe lock file")
    with open_archive(a.data_dir,a.account) as db, lock_path.open("a") as lock:
        try:
            fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
        except BlockingIOError:
            raise Failure("A sync for this account is already running") from None
        saved=db.execute("SELECT value FROM state WHERE key='starting_date'").fetchone()
        requested=a.from_date or (date.fromisoformat(saved[0]) if saved else today-timedelta(days=ACCESS_LOOKBACK))
        if not date(1990,1,1)<=requested<=end:
            raise Failure("Invalid requested range")
        with db:
            if not saved or requested<date.fromisoformat(saved[0]):
                db.execute("INSERT OR REPLACE INTO state VALUES ('starting_date',?)",(requested.isoformat(),))
        covered=[(date.fromisoformat(x),date.fromisoformat(y)) for x,y in db.execute("SELECT start,end FROM periods")]
        wants=plan(requested,end,today,covered,a.historical,a.replay_days)
        token=token_from(a.token_file) if wants else None
        for start,stop in wants:
            last=db.execute("SELECT value FROM state WHERE key='last_request'").fetchone()
            if last:
                delay=float(last[0])+31-clock()
                if delay>0: wait(min(delay,31))
            with db:
                db.execute("INSERT OR REPLACE INTO state VALUES ('last_request',?)",(str(clock()),))
            raw=fetch(token,start,stop)
            rows=decode(raw,a.account,start,stop)
            archive(db,start,stop,raw,rows)
        number=db.execute("SELECT count(*) FROM transactions").fetchone()[0]
        if a.jsonl:
            path=a.data_dir/(a.account+".jsonl")
            with tempfile.NamedTemporaryFile(mode="w",encoding="utf-8",dir=a.data_dir,delete=False) as f:
                temp=Path(f.name)
                try:
                    for (row,) in db.execute("SELECT json FROM transactions ORDER BY day,id"):
                        f.write(row+"\n")
                    f.flush();os.fsync(f.fileno())
                    os.replace(temp,path)
                finally:
                    temp.unlink(missing_ok=True)
        covered=[(date.fromisoformat(x),date.fromisoformat(y)) for x,y in db.execute("SELECT start,end FROM periods")]
        gaps=plan(requested,end,today,covered,True,0)
        print(json.dumps({"completed_periods_this_run":len(wants),"transactions_total":number,
                          "uncovered_periods":[[str(x),str(y)] for x,y in gaps]},ensure_ascii=False))
        return 4 if gaps else 0


def main():
    os.umask(0o077)
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--account",required=True)
    p.add_argument("--token-file",required=True,type=Path)
    p.add_argument("--data-dir",required=True,type=Path)
    p.add_argument("--from-date",type=date.fromisoformat)
    p.add_argument("--to-date",type=date.fromisoformat)
    p.add_argument("--historical",action="store_true",help="allow older windows after manual unlock")
    p.add_argument("--replay-days",type=int,default=7)
    p.add_argument("--jsonl",action="store_true")
    try:
        return run(p.parse_args())
    except Failure as e:
        print(str(e),file=sys.stderr)
        return 1
    except (OSError,sqlite3.Error,ValueError,OverflowError):
        print("Local archive or configuration error; no unverified period was marked covered",file=sys.stderr)
        return 1


if __name__=="__main__":
    raise SystemExit(main())

