"""Exercise the aggregate report using synthetic Vela session records."""

from contextlib import closing
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest

from tool_baseline import baseline


def step(*names):
    calls = [{"id": i, "name": name, "arguments": {"Valid": {"path": "PRIVATE"}}}
             for i, name in enumerate(names)]
    results = [{"call": calls[i],
                "outcome": {"Error": {"message": "PRIVATE"}} if name == "shell"
                else {"Success": {"content": "界"}}} for i, name in enumerate(names)]
    return json.dumps({"executions": results,
                       "usage": {"input_tokens": 7, "output_tokens": 3}})


class BaselineTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "sample #1.db"
        with closing(sqlite3.connect(self.path)) as db:
            db.executescript("""
                CREATE TABLE sessions(session_id, deleted_at_ns);
                CREATE TABLE runs(run_id, session_id, parent_run_id, status, started_at_ns, finished_at_ns);
                CREATE TABLE history_items(run_id, session_id, kind, step_index, payload_json);
                INSERT INTO sessions VALUES (1,NULL),(2,1);
                INSERT INTO runs VALUES ('a',1,NULL,'Completed',0,4000000),
                    ('b',1,NULL,'Failed',0,1000000),('child',1,'a','Completed',0,1),
                    ('deleted',2,NULL,'Completed',0,1),('open',1,NULL,'Running',0,NULL);
            """)
            db.executemany("INSERT INTO history_items VALUES (?,1,'step',?,?)", [
                ("a", 2, step("shell")), ("a", 1, step("files", "files")),
                ("a", 3, step()), ("b", 1, step("shell", "files", "PRIVATE"))])
            db.commit()

    def test_step_counts_and_privacy(self):
        result = baseline(self.path)
        self.assertEqual((result["runs"], result["steps"], result["elapsed_ms"]), (2, 4, 5))
        self.assertEqual(result["first_read_or_shell_step"], {"mixed": 1, "read": 1})
        self.assertEqual(result["runs_with_later_shell"], 1)
        self.assertEqual(result["tool_errors"], {"shell": 2})
        self.assertEqual(result["input_tokens"], 28)
        self.assertEqual(result["result_text_bytes"], 26)
        self.assertNotIn("PRIVATE", json.dumps(result))

    def test_range_calls_count_files_plans_once(self):
        record = json.loads(step("files", "files"))
        read = {"op": "read", "ranges": [[1, 3]], "path": "PRIVATE"}
        record["executions"][0]["call"]["arguments"] = {"Valid": {"ops": [read, read]}}
        record["executions"][1]["call"]["arguments"] = {"Valid": {"ops": None}}
        with closing(sqlite3.connect(self.path)) as db:
            db.execute("INSERT INTO history_items VALUES ('b',1,'step',0,?)", (json.dumps(record),))
            db.commit()
        result = baseline(self.path, "b")
        self.assertEqual(result["range_calls"], 1)
        self.assertNotIn("PRIVATE", json.dumps(result))

    def test_resume_is_separate_from_fresh_read_and_never_exports_handles(self):
        record = json.loads(step("files", "files"))
        for execution in record["executions"]:
            call = execution["call"]
            call["arguments"] = {"Valid": {"resume": "PRIVATE"}}
        record["executions"][1]["outcome"] = {"Error": {"message": "PRIVATE"}}
        with closing(sqlite3.connect(self.path)) as db:
            db.execute("INSERT INTO history_items VALUES ('b',1,'step',0,?)", (json.dumps(record),))
            db.commit()
        result = baseline(self.path, "b")
        self.assertEqual((result["resume_calls"], result["resume_errors"]), (2, 1))
        self.assertEqual(result["tool_calls"]["files"], 3)
        self.assertEqual(result["runs_with_later_shell"], 0)
        self.assertNotIn("PRIVATE", json.dumps(result))

    def test_partial_edit_counts_confirmed_files_without_leaking_content(self):
        record = json.loads(step("edit"))
        report = {"kind": "edit", "ops": [{"status": s, "path": "PRIVATE"}
                  for s in ("committed", "unknown", "committed")], "files": [{"diff": "PRIVATE"}]}
        record["executions"][0]["outcome"] = {"Error": {"message": "ops=NNN", "report": report}}
        with closing(sqlite3.connect(self.path)) as db:
            db.execute("INSERT INTO history_items VALUES ('b',1,'step',0,?)", (json.dumps(record),))
            db.commit()
        result = baseline(self.path, "b")
        self.assertEqual((result["edit_ops"], result["committed_ops"], result["unknown_ops"],
                          result["committed_files"]), (3, 2, 1, 1))
        self.assertNotIn("PRIVATE", json.dumps(result))

    def test_filter_and_read_only(self):
        self.assertEqual(baseline(self.path, "b")["runs_with_later_shell"], 0)
        self.assertEqual(baseline(self.path, "missing")["runs"], 0)
        absent = self.path.with_name("missing.db")
        with self.assertRaises(sqlite3.OperationalError):
            baseline(absent)
        self.assertFalse(absent.exists())


if __name__ == "__main__":
    unittest.main()
