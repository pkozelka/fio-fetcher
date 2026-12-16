import contextlib
import io
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from datetime import date, timedelta
from urllib.error import URLError

from fio_sync import Failure, archive, bank_fetch, decode, open_archive, plan, run

NOW=date(2026,12,10)
TOKEN="Z"*64
ACCOUNT="1234567890"

def item(i,d,amount="-17.030",currency="CZK",counterparty=None):
    return {"column22":{"value":str(i)},"column0":{"value":str(d)+"+0100"},
            "column1":{"value":amount},"column14":{"value":currency,"id":14},
            "column2":None if counterparty is None else {"value":counterparty,"id":2}}

def payload(start,end,rows=None,account=ACCOUNT):
    return json.dumps({"accountStatement":{"info":{
        "accountId":account,"bankId":"2010","dateStart":str(start)+"+01:00","dateEnd":str(end)+"+0100"
    },"transactionList":None if rows is None else {"transaction":rows}}}).encode()

class Sync(unittest.TestCase):
    def setUp(self):
        self.temp=tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root=Path(self.temp.name)
        key=self.root/"private"
        key.write_text(TOKEN)
        self.args=SimpleNamespace(account=ACCOUNT,data_dir=self.root,token_file=key,
                                  from_date=NOW-timedelta(days=20),to_date=NOW,
                                  historical=False,replay_days=7,jsonl=True)
        self.clock=100.0
        self.calls=[]
    def invoke(self,fetch):
        def logged(token,start,end):
            self.assertEqual(token,TOKEN)
            self.calls.append((self.clock,start,end))
            return fetch(start,end)
        def wait(s):
            self.clock+=s
        with contextlib.redirect_stdout(io.StringIO()) as out:
            rc=run(self.args,today=NOW,fetch=logged,wait=wait,clock=lambda:self.clock)
        return rc,json.loads(out.getvalue())
    def test_first_run_and_incremental_same_day(self):
        self.assertEqual(self.invoke(lambda a,b: payload(a,b,[item(7,b)]))[1]["transactions_total"],1)
        rc,s=self.invoke(lambda a,b: payload(a,b,[item(7,b),item(8,b)]))
        self.assertEqual((rc,s["transactions_total"]),(0,2))
        self.assertEqual(self.calls[1][1],NOW-timedelta(days=6))
        self.assertGreaterEqual(self.calls[1][0]-self.calls[0][0],31)
        rows=[json.loads(i) for i in (self.root/(ACCOUNT+".jsonl")).read_text().splitlines()]
        self.assertEqual([(r["id"],r["amount"]) for r in rows],[(7,"-17.030"),(8,"-17.030")])
    def test_error_keeps_gap_even_when_later_dates_already_stored(self):
        with open_archive(self.root,ACCOUNT) as db:
            s=NOW-timedelta(days=7)
            archive(db,s,NOW,payload(s,NOW),{})
        self.args.replay_days=0
        with self.assertRaises(Failure):
            self.invoke(lambda a,b:payload(a,b,[{"broken":True}]))
        with open_archive(self.root,ACCOUNT) as db:
            self.assertEqual(db.execute("SELECT COUNT(*) FROM periods").fetchone()[0],1)
        rc,result=self.invoke(payload)
        self.assertEqual((rc,result["uncovered_periods"]),(0,[]))
        self.assertEqual(self.calls[-1][1:],(NOW-timedelta(days=20),NOW-timedelta(days=8)))
    def test_locked_history_is_reported_as_uncovered_and_can_be_replayed(self):
        old=NOW-timedelta(days=100)
        self.args.from_date=old
        rc,s=self.invoke(payload)
        self.assertEqual(rc,4)
        self.assertEqual(s["uncovered_periods"],[[str(old),str(NOW-timedelta(days=90))]])
        self.args.historical=True
        rc,s=self.invoke(payload)
        self.assertEqual((rc,s["uncovered_periods"]),(0,[]))
        self.assertEqual(self.calls[-1][1:],(old,NOW-timedelta(days=90)))
    def test_empty_success_is_durable_and_not_refetched_without_replay(self):
        self.args.replay_days=0
        self.invoke(payload)
        rc,s=self.invoke(payload)
        self.assertEqual((rc,s["completed_periods_this_run"],s["transactions_total"]),(0,0,0))
        self.assertEqual(len(self.calls),1)
    def test_documented_currency_field_with_and_without_counterparty(self):
        rows=[item(1,NOW,currency="USD",counterparty="123456789"),item(2,NOW,currency="CZK")]
        parsed=decode(payload(NOW,NOW,rows),ACCOUNT,NOW,NOW)
        self.assertEqual([json.loads(parsed[i][1])["currency"] for i in (1,2)],["USD","CZK"])
    def test_missing_currency_wrong_account_clipped_period_and_duplicate_fail(self):
        bad=item(1,NOW);del bad["column14"]
        for body in (payload(NOW,NOW,[bad]),payload(NOW,NOW,account="9"),
                     payload(NOW-timedelta(days=1),NOW),payload(NOW,NOW,[item(1,NOW),item(1,NOW)])):
            with self.assertRaises(Failure):decode(body,ACCOUNT,NOW,NOW)
    def test_replay_does_not_silently_remove_a_transaction(self):
        self.invoke(lambda a,b:payload(a,b,[item(7,b)]))
        with self.assertRaisesRegex(Failure,"Previously archived ID"):
            self.invoke(payload)
        with open_archive(self.root,ACCOUNT) as db:
            self.assertEqual(db.execute("SELECT COUNT(*) FROM transactions").fetchone()[0],1)

    def test_network_error_does_not_log_secret_or_non_get_request(self):
        class Fake:
            def open(self,req,timeout):
                if req.method!="GET": raise AssertionError("not a GET")
                raise URLError(req.full_url)
        with self.assertRaises(Failure) as err:bank_fetch(TOKEN,NOW,NOW,Fake())
        self.assertNotIn(TOKEN,str(err.exception))
        self.assertTrue(err.exception.__suppress_context__)
    def test_nominal_full_access_period_is_one_request_and_bounded(self):
        floor=NOW-timedelta(days=89)
        self.assertEqual(plan(floor,NOW,NOW,[],False,7),[(floor,NOW)])

if __name__=="__main__":
    unittest.main()

