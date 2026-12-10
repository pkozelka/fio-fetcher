import sqlite3
import tempfile
import unittest
from pathlib import Path

from fio_csv_import import Failure, import_csv

class CsvImport(unittest.TestCase):
    def setUp(self):
        tmp=tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root=Path(tmp.name)
        self.account="1234567890"
        self.p=self.root/f"Pohyby_na_uctu-{self.account}_20000101-20261210.csv"
        self.p.touch(mode=0o600)
        self.p.write_text("Datum;Objem;Měna;Poznámka\n1.2.2026;-1 234,56;CZK;žluťoučký\n1.2.2026;-1 234,56;CZK;žluťoučký\n",encoding="utf-8-sig")

    def test_hash_idempotent_but_identical_payments_remain(self):
        a=import_csv(self.root,self.p,self.account,"Fixture")
        b=import_csv(self.root,self.p,self.account,"Fixture")
        self.assertEqual((a["inserted"],b["inserted"],b["rows_in_source"]),(2,0,2))
        with sqlite3.connect(self.root/(self.account+".sqlite")) as db:
            self.assertEqual(db.execute("SELECT amount FROM csv_movements ORDER BY source_row").fetchall(),
                             [("-1234.56",),("-1234.56",)])
            self.assertEqual(db.execute("SELECT COUNT(*) FROM periods").fetchone()[0],0)
            self.assertEqual(db.execute("SELECT COUNT(*) FROM transactions").fetchone()[0],0)

    def test_wrong_account_does_not_create_archive(self):
        with self.assertRaises(Failure):
            import_csv(self.root,self.p,"9876543210","Fixture")
        self.assertFalse((self.root/"9876543210.sqlite").exists())

    def test_malformed_row_rejects_source(self):
        self.p.write_text("Datum;Objem;Měna\n1.2.2026;xyz;CZK\n")
        with self.assertRaises(Failure):
            import_csv(self.root,self.p,self.account,"Fixture")
        self.assertFalse((self.root/(self.account+".sqlite")).exists())

if __name__=="__main__":
    unittest.main()

