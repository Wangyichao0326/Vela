"""Synthetic four-arm trials. Never read a user's session database during tests."""

from contextlib import closing
from copy import deepcopy
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest

from test_tool_baseline import step
from tool_baseline import baseline
from tool_comparison import STRATEGIES, compare, plan


class ComparisonTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name) / "trials #1.db"
        self.design = plan(1, 2, 13, ["trace"])
        with closing(sqlite3.connect(self.path)) as db:
            db.executescript("""
                CREATE TABLE sessions(session_id, deleted_at_ns, working_directory);
                CREATE TABLE runs(run_id, session_id, parent_run_id, status, started_at_ns, finished_at_ns);
                CREATE TABLE history_items(run_id, session_id, kind, step_index, payload_json);
            """)
            db.execute("INSERT INTO sessions VALUES (1,NULL,?)", (str(self.path.parent.resolve()),))
            for i, row in enumerate(self.design["rows"]):
                run, strategy = f"PRIVATE-{i}", row["strategy"]
                row.update(run_id=run, conditions="a" * 64, passed=row["repeat"] == 2,
                           first="structured", first_step=1)
                db.execute("INSERT INTO runs VALUES (?,1,NULL,'Completed',0,?)",
                           (run, row["repeat"] * 1_000_000))
                if strategy == "shell":
                    row["first"] = "shell"
                    steps = [step("shell")]
                elif strategy == "files":
                    steps = [step("files", "edit"), step("shell")]
                    if row["repeat"] == 1:
                        row.update(fallback_step=2, reason="density")
                for index, payload in enumerate(steps, 1):
                    record = dict(json.loads(payload), step_index=index, run_id=run)
                    if strategy == "files" and index == 1:
                        record["executions"][0]["call"]["arguments"]["Valid"]["ops"] = [dict(op="read", id="r", path="a", ranges=[[1, 1]])]
                    db.execute("INSERT INTO history_items VALUES (?,1,'step',?,?)",
                               (run, index, json.dumps(record)))
            db.commit()

    def test_matched_rates_costs_and_anonymity(self):
        report = compare(self.path, self.design)
        self.assertNotIn("PRIVATE", json.dumps(report))
        self.assertNotIn("a" * 64, json.dumps(report))
        groups = {group["strategy"]: group for group in report}
        self.assertEqual(set(groups), set(STRATEGIES))
        self.assertEqual(groups["shell"]["shell_first_rate"], 1)
        self.assertIsNone(groups["shell"]["fallback_rate"])
        group = groups["files"]
        self.assertEqual(group["range_calls"], 2)
        self.assertEqual(group["success_rate"], 0.5)
        self.assertEqual(group["costs"]["elapsed_ms"], dict(total=3, median=1.5, p95=2))
        self.assertEqual(group["costs"]["steps"]["median"], 2)
        self.assertEqual(group["costs"]["calls"]["median"], 3)
        self.assertEqual(group["costs"]["input_tokens"]["total"], 28)
        self.assertEqual(group["fallback_rate"], 0.5)
        self.assertEqual(group["fallback_reasons"], {"density": 1})
        self.assertEqual(group["tool_errors"], {"shell": 2})

    def test_working_directory_scope(self):
        self.assertEqual(baseline(self.path, working_directory=self.path.parent)["runs"], 4)
        self.assertEqual(baseline(self.path, working_directory=self.path)["runs"], 0)

    def test_incomplete_mismatched_and_duplicate_trials_fail(self):
        data = deepcopy(self.design)
        data["rows"].pop()
        with self.assertRaises(ValueError):
            compare(self.path, data)
        for changes in (dict(run_id="missing"), dict(run_id=self.design["rows"][1]["run_id"]),
                        dict(passed=None), dict(task="PRIVATE"), dict(conditions="b" * 64),
                        dict(first_step=99), dict(reason="PRIVATE"), dict(fallback_step=1, reason="cost")):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                data = deepcopy(self.design)
                data["rows"][0].update(changes)
                compare(self.path, data)

    def test_ineligible_runs_and_wrong_strategy_fail(self):
        for clause in ("parent_run_id='parent'", "finished_at_ns=NULL", "status='Running'"):
            with closing(sqlite3.connect(self.path)) as db:
                db.execute(f"UPDATE runs SET {clause} WHERE run_id='PRIVATE-0'")
                db.commit()
            with self.assertRaises(ValueError):
                compare(self.path, self.design)
            with closing(sqlite3.connect(self.path)) as db:
                db.execute("UPDATE runs SET parent_run_id=NULL, finished_at_ns=1, status='Completed'")
                db.commit()
        shell = next(r for r in self.design["rows"] if r["strategy"] == "shell")
        with closing(sqlite3.connect(self.path)) as db:
            data = dict(json.loads(step("shell", "files")), step_index=1, run_id=shell["run_id"])
            db.execute("UPDATE history_items SET payload_json=? WHERE run_id=?",
                       (json.dumps(data), shell["run_id"]))
            db.commit()
        with self.assertRaises(ValueError):
            compare(self.path, self.design)

    def test_resume_cannot_be_used_as_first_structured_choice(self):
        row = next(r for r in self.design["rows"] if r["strategy"] == "files")
        data = dict(json.loads(step("files")), step_index=1, run_id=row["run_id"])
        data["executions"][0]["call"]["arguments"] = {"Valid": {"resume": "PRIVATE"}}
        with closing(sqlite3.connect(self.path)) as db:
            db.execute("UPDATE history_items SET payload_json=? WHERE run_id=? AND step_index=1",
                       (json.dumps(data), row["run_id"]))
            db.commit()
        with self.assertRaises(ValueError):
            compare(self.path, self.design)

    def test_seeded_schedule_and_full_coverage(self):
        full = plan(2, 3, 19)
        self.assertEqual(full, plan(2, 3, 19))
        self.assertEqual(len(full["rows"]), 2 * 3 * 7 * len(STRATEGIES))
        self.assertNotEqual(full["rows"], plan(2, 3, 18)["rows"])
        with self.assertRaises(ValueError):
            compare(self.path, full)


if __name__ == "__main__":
    unittest.main()
