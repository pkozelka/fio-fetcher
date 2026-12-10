#!/usr/bin/env python3
"""Import an Internetbanking CSV into a Fio account archive with provenance."""
import argparse
from contextlib import closing
import csv
from datetime import datetime
from decimal import Decimal
import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import re
import sys

from fio_sync import Failure, open_archive

SCHEMA = """
CREATE TABLE IF NOT EXISTS csv_sources (
  sha256 TEXT PRIMARY KEY, source_path TEXT NOT NULL, account_label TEXT NOT NULL,
  row_count INTEGER NOT NULL, first_day TEXT, last_day TEXT
);
CREATE TABLE IF NOT EXISTS csv_movements (
  source_sha256 TEXT NOT NULL REFERENCES csv_sources(sha256), source_row INTEGER NOT NULL,
  day TEXT NOT NULL, amount TEXT NOT NULL, currency TEXT NOT NULL, fields_json TEXT NOT NULL,
  PRIMARY KEY (source_sha256, source_row)
);
CREATE INDEX IF NOT EXISTS csv_movements_day ON csv_movements(day);
"""


def parse(data):
    reader=csv.DictReader(io.StringIO(data.decode("utf-8-sig"),newline=""),delimiter=";",strict=True)
    names=reader.fieldnames or []
    if not {"Datum","Objem","Měna"}.issubset(names) or len(set(names))!=len(names):
        raise Failure("Unrecognized Fio CSV header")
    rows=[]
    for number,row in enumerate(reader,1):
        try:
            if None in row or any(v is None for v in row.values()):
                raise ValueError
            value=row["Datum"].strip()
            day=None
            for fmt in ("%d.%m.%Y","%Y-%m-%d","%d. %m. %Y"):
                try:
                    day=datetime.strptime(value,fmt).date()
                    break
                except ValueError:
                    pass
            if day is None:
                raise ValueError
            amount=Decimal(re.sub(r"\s","",row["Objem"]).replace(",","."))
            currency=row["Měna"].strip()
            if not amount.is_finite() or not re.fullmatch(r"[A-Z]{3}",currency):
                raise ValueError
            rows.append((number,day.isoformat(),str(amount),currency,json.dumps(row,ensure_ascii=False)))
        except (ValueError,TypeError,ArithmeticError):
            raise Failure(f"Invalid record {number}; no rows imported") from None
    return rows


def import_csv(data_dir, source, account, label):
    if not re.fullmatch(r"[0-9]{1,10}",account):
        raise Failure("Expected Fio account number")
    matching=re.fullmatch(r"Pohyby_na_uctu-([0-9]{1,10})_\d{8}-\d{8}\.csv",source.name)
    if not matching or matching[1]!=account:
        raise Failure("Fio CSV filename does not match the specified account")
    if data_dir.is_symlink() or source.is_symlink() or not source.is_file():
        raise Failure("Expected a regular CSV in the archive directory")
    st=source.stat()
    if st.st_uid!=os.getuid() or st.st_mode & 0o077:
        raise Failure("CSV must be owner-only")
    home=data_dir.resolve(strict=True)
    if home.stat().st_uid!=os.getuid() or home.stat().st_mode & 0o077:
        raise Failure("Archive directory must be owner-only")
    path=source.resolve(strict=True)
    if not path.is_relative_to(home):
        raise Failure("Store a private copy in the data directory first")
    with path.open("rb") as f:
        raw=f.read(32*1024*1024+1)
    if len(raw)>32*1024*1024:
        raise Failure("CSV exceeds configured size limit")
    rows=parse(raw)
    digest=hashlib.sha256(raw).hexdigest()
    first=min((r[1] for r in rows),default=None)
    last=max((r[1] for r in rows),default=None)
    lock_path=data_dir/(account+".lock")
    fd=os.open(lock_path,os.O_NOFOLLOW|os.O_CREAT|os.O_WRONLY,0o600)
    with os.fdopen(fd,"a") as lock:
        fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
        with closing(open_archive(data_dir,account)) as db:
            db.execute("PRAGMA foreign_keys=ON")
            db.executescript(SCHEMA)
            with db:
                new=db.execute("INSERT OR IGNORE INTO csv_sources VALUES (?,?,?,?,?,?)",
                              (digest,str(path.relative_to(home)),label,len(rows),first,last)).rowcount
                if new:
                    db.executemany("INSERT INTO csv_movements VALUES (?,?,?,?,?,?)",((digest,*r) for r in rows))
                count=db.execute("SELECT COUNT(*) FROM csv_movements WHERE source_sha256=?", (digest,)).fetchone()[0]
                if count!=len(rows):
                    raise Failure("Stored row count does not match source")
    return {"inserted":count if new else 0,"rows_in_source":count,"first_activity":first,"last_activity":last}


def main():
    os.umask(0o077)
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--data-dir",required=True,type=Path)
    p.add_argument("--csv",required=True,type=Path)
    p.add_argument("--account",required=True)
    p.add_argument("--label",required=True)
    a=p.parse_args()
    try:
        print(json.dumps(import_csv(a.data_dir,a.csv,a.account,a.label)))
        return 0
    except Failure as e:
        print(str(e),file=sys.stderr)
    except (OSError,csv.Error,UnicodeError,sqlite3.Error):
        print("CSV import failed; verify input format or archive availability",file=sys.stderr)
    return 1


if __name__=="__main__":
    raise SystemExit(main())

