"""Plan randomized, matched files-versus-shell trials or aggregate labelled root runs."""

import argparse
from collections import Counter, defaultdict
from contextlib import closing
import json
from pathlib import Path
import random
import re
import sqlite3
from statistics import median

from tool_baseline import OP_METRICS, count_step, run_rows

STRATEGIES = ("files", "shell")
TASKS = ("locate", "trace", "ranges", "queries", "stale_edit", "recovery", "diagnosis")
REASONS = {"cost", "density", "unsupported", "limit", "error", "permission", "other"}
STRUCTURED = {"files", "edit"}
METRICS = ("steps", "calls", "input_tokens", "output_tokens", "result_text_bytes", "elapsed_ms")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def plan(models, repeats, seed, tasks=TASKS):
    require(type(seed) is int, "invalid seed")
    require(type(models) is int and 1 <= models <= 100, "invalid model count")
    require(type(repeats) is int and 1 <= repeats <= 1000, "invalid repetition count")
    require(isinstance(tasks, (tuple, list)) and tasks and set(tasks) <= set(TASKS) and len(tasks) == len(set(tasks)), "invalid tasks")
    rng = random.Random(seed)
    rows = []
    for model in range(1, models + 1):
        for task in tasks:
            for repeat in range(1, repeats + 1):
                for strategy in rng.sample(STRATEGIES, len(STRATEGIES)):
                    rows.append(dict(model=model, task=task, repeat=repeat, strategy=strategy,
                                     conditions=None, run_id=None, passed=None, first=None,
                                     first_step=None, fallback_step=None, reason=None))
    return dict(models=models, repeats=repeats, seed=seed, tasks=list(tasks), rows=rows)


def validated_rows(manifest):
    # Rebuild the design so omitted blocks and reordered arms cannot quietly skew results.
    expected = plan(manifest["models"], manifest["repeats"], manifest["seed"], manifest["tasks"])
    seen, conditions = set(), {}
    for row, template in zip(manifest["rows"], expected["rows"], strict=True):
        require(row.keys() == template.keys(), "unexpected fields")
        for key in ("model", "task", "repeat", "strategy"):
            require(type(row[key]) is type(template[key]) and row[key] == template[key],
                    "trial order or group mismatch")
        signature = row["conditions"]
        require(isinstance(signature, str) and re.fullmatch("[0-9a-f]{64}", signature),
                "missing conditions fingerprint")
        key = (row["model"], row["task"])
        require(conditions.setdefault(key, signature) == signature, "unmatched trial conditions")
        run = row["run_id"]
        require(isinstance(run, str) and run.strip() and run not in seen, "missing or reused run")
        seen.add(run)
        require(type(row["passed"]) is bool, "missing task verdict")
        yield row


def check_choice(row, steps):
    """Only a reviewer can identify the primary goal, e.g. exclude unrelated test commands."""
    first, index, later = row["first"], row["first_step"], row["fallback_step"]
    require(first in ("shell", "structured", "mixed", "none", "excluded"), "missing choice")
    if first in ("none", "excluded"):
        require(index is None, "unexpected choice index")
    else:
        require(type(index) is int and index in steps, "missing choice step")
        if first in ("shell", "mixed"):
            require("shell" in steps[index], "missing shell evidence")
        if first in ("structured", "mixed"):
            require(bool(steps[index] & STRUCTURED), "missing structured evidence")
    if later is None:
        require(row["reason"] is None, "unexpected reason")
    else:
        require(first == "structured" and type(later) is int and later > index
                and "shell" in steps.get(later, set()), "unconfirmed fallback")
        require(row["reason"] in REASONS, "invalid fallback reason")


def check_strategy(step, strategy):
    # A hidden tool guessed by the model may yield a Tier 1 error, never a successful call.
    for result in step["executions"]:
        call = result["call"]
        if "Success" not in result["outcome"]:
            continue
        name = call["name"]
        if name == "shell":
            continue
        require(strategy == "files" and name in STRUCTURED, "unexpected tool")


def observe(db, row):
    totals, calls, errors, steps = Counter(), Counter(), Counter(), {}
    for _, status, elapsed, payload in run_rows(db, row["run_id"]):
        require(status in ("Completed", "Cancelled", "Failed") and elapsed >= 0, "invalid run")
        totals["elapsed_ms"] = elapsed // 1_000_000
        if payload is None:
            continue
        step = json.loads(payload)
        index = step["step_index"]
        require(type(index) is int and index == len(steps) + 1 and step["run_id"] == row["run_id"],
                "inconsistent step history")
        steps[index] = count_step(step, totals, calls, errors)
        check_strategy(step, row["strategy"])
    require("elapsed_ms" in totals, "missing finalized root run")
    check_choice(row, steps)
    totals["calls"] = sum(calls.values())
    return totals, calls, errors


def distribution(values):
    values.sort()
    return dict(total=sum(values), median=median(values), p95=values[(95 * len(values) - 1) // 100])


def summarize(samples):
    first, reasons, calls, errors = Counter(), Counter(), Counter(), Counter()
    costs = defaultdict(list)
    passed = 0
    for row, totals, requested, failed in samples:
        passed += row["passed"]
        first[row["first"]] += 1
        if row["reason"]:
            reasons[row["reason"]] += 1
        calls.update(requested)
        errors.update(failed)
        for key in METRICS:
            costs[key].append(totals[key])
    choices = first["structured"] + first["shell"] + first["mixed"]
    return dict(runs=len(samples), passed=passed, success_rate=passed / len(samples),
                tool_calls=calls, tool_errors=errors, first=first, choices=choices,
                shell_first_rate=first["shell"] / choices if choices else None,
                fallbacks=sum(reasons.values()), fallback_reasons=reasons,
                fallback_rate=sum(reasons.values()) / first["structured"] if first["structured"] else None,
                operations={key: sum(s[1][key] for s in samples) for key in OP_METRICS},
                range_calls=sum(s[1]["range_calls"] for s in samples),
                resume_calls=sum(s[1]["resume_calls"] for s in samples),
                resume_errors=sum(s[1]["resume_errors"] for s in samples),
                costs={key: distribution(values) for key, values in costs.items()})


def compare(path, manifest):
    groups = defaultdict(list)
    with closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True)) as db:
        db.execute("PRAGMA query_only=ON")
        db.execute("BEGIN")
        for n, row in enumerate(validated_rows(manifest), 1):
            try:
                groups[row["model"], row["task"], row["strategy"]].append((row, *observe(db, row)))
            except (ValueError, KeyError, TypeError, AttributeError) as error:
                raise ValueError(f"inconsistent trial {n}") from error
    return [dict(model=model, task=task, strategy=strategy, **summarize(samples))
            for (model, task, strategy), samples in sorted(groups.items())]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    generate = modes.add_parser("plan")
    generate.add_argument("--models", type=int, default=1)
    generate.add_argument("--repeats", type=int, required=True)
    generate.add_argument("--seed", type=int, required=True)
    generate.add_argument("--tasks", nargs="+", choices=TASKS, default=TASKS)
    report = modes.add_parser("report")
    report.add_argument("snapshot", type=Path)
    report.add_argument("manifest", type=Path)
    args = parser.parse_args()
    try:
        if args.mode == "plan":
            result = plan(args.models, args.repeats, args.seed, args.tasks)
        else:
            result = compare(args.snapshot, json.loads(args.manifest.read_text(encoding="utf-8")))
    except (sqlite3.Error, KeyError, TypeError, ValueError, AttributeError, OSError, RecursionError):
        parser.error("incomplete or inconsistent trial data. Check plan, labels and finalized root runs")
    print(json.dumps(result, indent=2, sort_keys=True, allow_nan=False))


if __name__ == "__main__":
    main()
