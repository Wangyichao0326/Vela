"""Aggregate finalized root runs from a Vela SQLite snapshot without exporting content."""

import argparse
from collections import Counter
from contextlib import closing
from itertools import groupby
import json
from pathlib import Path
import sqlite3

READ_TOOLS = {"files"}
TOOLS = READ_TOOLS | {"shell", "edit", "web_search", "discover_tools"}
ROWS = """
SELECT r.run_id, r.status, r.finished_at_ns - r.started_at_ns, h.payload_json
FROM runs r JOIN sessions s ON s.session_id = r.session_id
LEFT JOIN history_items h ON h.run_id = r.run_id
  AND h.session_id = r.session_id AND h.kind = 'step'
WHERE r.parent_run_id IS NULL AND r.finished_at_ns IS NOT NULL
  AND s.deleted_at_ns IS NULL AND (? IS NULL OR r.run_id = ?)
"""
ORDER = " ORDER BY r.run_id, h.step_index"


def run_rows(db, run_id=None, working_directory=None):
    query, params = ROWS, (run_id, run_id)
    if working_directory is not None:
        query += " AND s.working_directory = ?"
        params += (str(working_directory.resolve()),)
    return db.execute(query + ORDER, params)


def count_report(report, totals):
    """Count only fixed labels. Do not export argument, diagnostic or diff text."""
    if not report:
        return
    if report["kind"] == "operations":
        for op in report["ops"]:
            totals["files_ops"] += 1
            totals["files_incomplete"] += int(op["status"] != "ok")
            totals["files_truncated"] += int(op["continued"] or op["capture_limit"])
    elif report["kind"] == "edit":
        for op in report["ops"]:
            totals["edit_ops"] += 1
            totals["committed_ops"] += int(op["status"] == "committed")
            totals["unknown_ops"] += int(op["status"] == "unknown")
        totals["committed_files"] += len(report["files"])
    elif report["kind"] == "unknown":
        totals["lost_edit_reports"] += 1


OP_METRICS = ("files_ops", "files_incomplete", "files_truncated", "edit_ops",
              "committed_ops", "unknown_ops", "committed_files", "lost_edit_reports")


def count_step(step, totals, calls, errors):
    """Measure one persisted generation, even if it contains several tool calls."""
    totals["steps"] += 1
    for key in ("input_tokens", "output_tokens"):
        totals[key] += step["usage"][key]
    names = set()
    for result in step["executions"]:
        call = result["call"]
        name = call["name"] if call["name"] in TOOLS else "other"
        calls[name] += 1
        outcome = result["outcome"]
        args = call.get("arguments", {}).get("Valid")
        if isinstance(args, dict) and (
            (name == "files" and isinstance(args.get("ops"), list)
                and any(isinstance(op, dict) and op.get("op") == "read" and "ranges" in op
                        for op in args["ops"]))
        ):
            totals["range_calls"] += 1
        if name == "files" and isinstance(args, dict) and "resume" in args:
            # A continuation can be shell output. Do not count it as a new file read.
            totals["resume_calls"] += 1
            totals["resume_errors"] += int("Error" in outcome)
        else:
            names.add(name)
        if name in {"files", "edit"}:
            count_report(outcome.get("Success", outcome.get("Error")).get("report"), totals)
        if "Error" in outcome:
            errors[name] += 1
            text = outcome["Error"]["message"]
        else:
            text = outcome["Success"]["content"]
        totals["result_text_bytes"] += len(text.encode("utf-8"))
    return names


def baseline(path: Path, run_id=None, working_directory=None):
    totals = Counter(runs=0, steps=0, input_tokens=0, output_tokens=0, result_text_bytes=0,
                     elapsed_ms=0, runs_with_later_shell=0, range_calls=0, resume_calls=0, resume_errors=0)
    calls, errors, statuses, first = Counter(), Counter(), Counter(), Counter()
    with closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True)) as db:
        db.execute("PRAGMA query_only=ON")
        rows = run_rows(db, run_id, working_directory)
        for _, group in groupby(rows, key=lambda row: row[0]):
            seen_read = later_shell = False
            first_choice = "none"
            for _, status, elapsed, payload in group:
                if payload is None:
                    continue
                names = count_step(json.loads(payload), totals, calls, errors)
                read, shell = bool(names & READ_TOOLS), "shell" in names
                if first_choice == "none" and (read or shell):
                    first_choice = "mixed" if read and shell else "shell" if shell else "read"
                later_shell |= seen_read and shell
                seen_read |= read
            totals["runs"] += 1
            totals["runs_with_later_shell"] += later_shell
            totals["elapsed_ms"] += elapsed // 1_000_000
            statuses[status if status in {"Completed", "Failed", "Cancelled"} else "other"] += 1
            first[first_choice] += 1
    return dict(totals, tool_calls=calls, tool_errors=errors, run_status=statuses,
                first_read_or_shell_step=first)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshot", type=Path)
    parser.add_argument("--run-id", help="restrict to one root run")
    parser.add_argument("--working-directory", type=Path, help="only sessions using this directory")
    args = parser.parse_args()
    try:
        result = baseline(args.snapshot, args.run_id, args.working_directory)
    except (sqlite3.Error, KeyError, TypeError, ValueError, AttributeError, OSError, RecursionError):
        parser.error("could not read a consistent Vela SQLite snapshot")
    if not result["runs"]:
        parser.error("no matching finalized root runs")
    print(json.dumps(result, sort_keys=True, indent=2))


if __name__ == "__main__":
    main()
