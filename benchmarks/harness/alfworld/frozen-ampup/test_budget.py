"""Financial guard tests: no external calls or real credentials."""
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import tempfile
import unittest
from budget_gateway import Ledger, prepare


class BudgetTests(unittest.TestCase):
    def setUp(self):
        self.temp=tempfile.TemporaryDirectory()
        self.path=Path(self.temp.name)/'ledger.json'
    def tearDown(self): self.temp.cleanup()

    def test_concurrent_reservations_cannot_overspend(self):
        ledger=Ledger(self.path,cap=1)
        def reserve(_):
            try: return ledger.reserve('model',0.4,'memstore-learning','hash')
            except ValueError: return None
        with ThreadPoolExecutor(max_workers=8) as p: ids=list(p.map(reserve,range(20)))
        self.assertEqual(sum(x is not None for x in ids),2)
        self.assertLessEqual(ledger.total(),1)

    def test_unknown_charge_survives_restart(self):
        ledger=Ledger(self.path,cap=1)
        id=ledger.reserve('model',0.8,'memstore-learning','hash')
        ledger.finish(id,None,{},None,'connection_error')
        restored=Ledger(self.path,cap=1)
        with self.assertRaises(ValueError): restored.reserve('model',0.3,'memstore-learning','hash')

    def test_real_charge_releases_only_unused_reservation(self):
        ledger=Ledger(self.path,cap=1)
        id=ledger.reserve('model',0.8,'memstore-learning','hash')
        ledger.finish(id,0.2,{'cost':0.2},'gen-1','complete')
        ledger.reserve('model',0.7,'memstore-learning','hash')
        self.assertAlmostEqual(ledger.total(),0.9)

    def test_overrun_stops_future_calls(self):
        ledger=Ledger(self.path,cap=1)
        id=ledger.reserve('model',0.2,'memstore-learning','hash')
        ledger.finish(id,0.3,{},'gen-1','complete')
        with self.assertRaises(ValueError): ledger.reserve('model',0.01,'memstore-learning','hash')

    def test_training_cannot_consume_learning_reserve(self):
        ledger=Ledger(self.path)
        ledger.reserve('model',14.9,'training','hash')
        with self.assertRaises(ValueError): ledger.reserve('model',0.2,'training','hash')
        ledger.reserve('model',5,'memstore-learning','hash')

    def test_prepare_caps_output_and_limits_providers(self):
        body,bound=prepare({'model':'anthropic/claude-haiku-5.5','messages':[{'role':'user','content':'hello'}],
                            'max_tokens':100000})
        self.assertEqual(body['max_tokens'],4096)
        self.assertEqual(body['provider']['max_price']['prompt'],0.1)
        self.assertGreater(bound,4096*0.5/1000000)
        with self.assertRaises(ValueError): prepare({'model':'unapproved','messages':[]})


if __name__=='__main__': unittest.main()
