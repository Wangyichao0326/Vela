#!/usr/bin/env python3
"""Offline scripted-model demo for Vela's Manager/Worker flow (used by scripts/demo.tape).

  python3 scripts/demo.py              # interactive TUI in the current terminal (used by VHS)
  python3 scripts/demo.py --selftest   # automated check of the story and final summary

Vela's TUI, core, Manager/Worker runs (read_only worker, resume to write), `edit` and `shell`
tools are real. Only the OpenAI-compatible chat endpoint is a localhost scripted server.
"""

from __future__ import annotations

import fcntl
import json
import os
import pty
import re
import select
import shlex
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

PROMPT = "SAVE10 adds $5 shipping to a $50 cart. Fix it."
FIX_CMD = "python3 checkout.py --shipping SAVE10"
TEST_CMD = "python3 test_checkout.py -v"
CASES_CMD = "python3 checkout.py --cases SAVE10"
RULE_TEXT = "pre-discount merchandise >= $50 ships free; SAVE10 is 10% off; shipping is $5"


def _module_src(body: str) -> str:
    return f'''"""Checkout pricing (all amounts are integer cents)."""
import json
import sys

FREE_SHIP_MIN = 5000
SHIPPING_FEE = 500
COUPON_RATES = {{"SAVE10": 10}}


def quote(subtotal: int, coupon: str = "") -> dict:
    discounted = (subtotal * (100 - COUPON_RATES.get(coupon, 0)) + 50) // 100
{body}
    return {{
        "subtotal_cents": discounted,
        "shipping_cents": shipping,
        "total_cents": discounted + shipping,
    }}


if __name__ == "__main__":
    if "--cases" in sys.argv:
        coupon = sys.argv[sys.argv.index("--cases") + 1]
        print(json.dumps({{str(s): quote(s, coupon) for s in (4999, 5000, 5001)}}))
    else:
        coupon = sys.argv[sys.argv.index("--shipping") + 1] if "--shipping" in sys.argv else ""
        subtotal = int(sys.argv[sys.argv.index("--subtotal") + 1]) if "--subtotal" in sys.argv else 5000
        q = quote(subtotal, coupon)
        print(f"cart=${{subtotal/100:.2f}} coupon={{coupon}} -> "
              f"discounted=${{q['subtotal_cents']/100:.2f}} "
              f"shipping=${{q['shipping_cents']/100:.2f}} total=${{q['total_cents']/100:.2f}}")
'''


BODY_OLD = (
    '    # Free shipping check uses the discounted subtotal.\n'
    '    shipping = 0 if discounted >= FREE_SHIP_MIN else SHIPPING_FEE'
)
BODY_NEW = (
    '    # Free shipping threshold applies to pre-discount merchandise.\n'
    '    shipping = 0 if subtotal >= FREE_SHIP_MIN else SHIPPING_FEE'
)
CHECKOUT_OLD = _module_src(BODY_OLD)
ADDED_DIFF_LINE = "+    shipping = 0 if subtotal >= FREE_SHIP_MIN else SHIPPING_FEE"

TESTS_OLD = '''import unittest
from checkout import quote


class CheckoutTests(unittest.TestCase):
    def test_small_order_pays_shipping(self):
        self.assertEqual(quote(3000, "SAVE10")["shipping_cents"], 500)

    def test_no_coupon_free_shipping_at_50(self):
        self.assertEqual(quote(5000)["shipping_cents"], 0)

    def test_save10_at_50_charged_shipping(self):
        # Old assumption: threshold is checked after discount.
        self.assertEqual(quote(5000, "SAVE10")["shipping_cents"], 500)


if __name__ == "__main__":
    unittest.main()
'''

TEST_OLD_BLOCK = (
    '    def test_save10_at_50_charged_shipping(self):\n'
    '        # Old assumption: threshold is checked after discount.\n'
    '        self.assertEqual(quote(5000, "SAVE10")["shipping_cents"], 500)'
)
TEST_NEW_BLOCK = (
    '    def test_save10_at_50_ships_free(self):\n'
    '        q = quote(5000, "SAVE10")\n'
    '        self.assertEqual((q["shipping_cents"], q["total_cents"]), (0, 4500))\n\n'
    '    def test_save10_below_50_pays_shipping(self):\n'
    '        q = quote(4999, "SAVE10")\n'
    '        self.assertEqual((q["shipping_cents"], q["total_cents"]), (500, 4999))\n\n'
    '    def test_save10_above_50_ships_free(self):\n'
    '        q = quote(5001, "SAVE10")\n'
    '        self.assertEqual((q["shipping_cents"], q["total_cents"]), (0, 4501))'
)

EXPECTED_BEFORE = {4999: (500, 4999), 5000: (500, 5000), 5001: (500, 5001)}
EXPECTED_AFTER = {4999: (500, 4999), 5000: (0, 4500), 5001: (0, 4501)}


def is_error(text: str) -> bool:
    try:
        data = json.loads(text)
        return isinstance(data, dict) and "error" in data
    except ValueError:
        return False


def call_chunks(cid: str, name: str, args: dict, lead: str = "") -> list[dict]:
    out = [{"content": lead}] if lead else []
    out.append({"tool_calls": [{"index": 0, "id": cid, "type": "function",
                                "function": {"name": name, "arguments": ""}}]})
    raw = json.dumps(args)
    for i in range(0, len(raw), 64):
        out.append({"tool_calls": [{"index": 0, "function": {"arguments": raw[i:i + 64]}}]})
    return out


def text_chunks(text: str, width: int = 24) -> list[dict]:
    return [{"content": text[i:i + width]} for i in range(0, len(text), width)]


def money(cents: int) -> str:
    return f"${cents / 100:.2f}"


def clean_read(msg: dict) -> str:
    raw = str(msg.get("content", ""))
    return "" if is_error(raw) else re.sub(r"(?m)^\d+: ", "", raw)


def version_of(text: str) -> str:
    m = re.search(r"\[version=([0-9a-f]{32})\]", text)
    return m.group(1) if m else ""


def parse_cases(tool_text: str) -> dict[int, dict]:
    js = tool_text[tool_text.index("{"):tool_text.rindex("}") + 1]
    return {int(k): v for k, v in json.loads(js).items()}


def run_cases_in(workdir: Path, env: dict[str, str]) -> dict[int, dict]:
    p = subprocess.run(shlex.split(CASES_CMD), cwd=workdir, env=env,
                       capture_output=True, text=True, check=True)
    return parse_cases(p.stdout)


def cases_match(actual: dict[int, dict], expected: dict[int, tuple[int, int]]) -> bool:
    return set(actual) == set(expected) and all(
        (q.get("shipping_cents"), q.get("total_cents")) == expected[s] for s, q in actual.items()
    )


def ran_ok(tool_text: str) -> tuple[int, bool]:
    m = re.search(r"Ran (\d+) tests", tool_text)
    ok = bool(not is_error(tool_text) and m and re.search(r"\nOK\s*$", tool_text.strip()))
    return (int(m.group(1)) if (ok and m) else 0), ok


class Story:
    def __init__(self, before_cases: dict[int, dict]) -> None:
        self.before_cases = before_cases
        self.errors: list[str] = []
        self.repro_line = ""
        self.initial_tests = 0
        self.final_tests = 0

    def flash(self, tools: list, is_write: bool) -> tuple[list[dict], str, float, float]:
        return self._flash_write(tools) if is_write else self._flash_readonly(tools)

    def _flash_readonly(self, tools: list) -> tuple[list[dict], str, float, float]:
        k = len(tools)
        if k == 0:
            return (call_chunks("r1", "files", {"ops": [{"op": "read", "id": "r1", "path": "checkout.py"}]}),
                    "tool_calls", 0.8, 0.04)
        if k == 1:
            if BODY_OLD not in clean_read(tools[-1]):
                self.errors.append("read_only read mismatch")
            return (call_chunks("r2", "shell", {"command": FIX_CMD}, "Reproducing the $5 shipping charge."),
                    "tool_calls", 1.2, 0.03)
        if k == 2:
            out = str(tools[-1].get("content", ""))
            self.repro_line = out.strip().splitlines()[-1] if out.strip() else ""
            if is_error(out) or "shipping=$5.00 total=$50.00" not in self.repro_line:
                self.errors.append(f"repro did not show $5 shipping / $50 total: {out[:200]}")
            return (call_chunks("r3", "shell", {"command": TEST_CMD}, "Running the existing unit tests."),
                    "tool_calls", 1.3, 0.03)
        out = str(tools[-1].get("content", ""))
        self.initial_tests, ok = ran_ok(out)
        if not ok or self.initial_tests != 3:
            self.errors.append(f"expected 3 passing baseline tests, got {self.initial_tests}")
        report = (
            f"- Repro: `{self.repro_line}`\n"
            "- `checkout.py` checks `discounted` ($45.00 after SAVE10) against the $50 threshold.\n"
            f"- {self.initial_tests} tests pass; `test_save10_at_50_charged_shipping` expects the bug."
        )
        return text_chunks(report, 32), "stop", 0.5, 0.07

    def _flash_write(self, after: list) -> tuple[list[dict], str, float, float]:
        k = len(after)
        if k == 0:
            return (call_chunks("w1", "files", {"ops": [{"op": "read", "id": "r1", "path": "checkout.py"}]},
                                "Switching free shipping to pre-discount merchandise."),
                    "tool_calls", 1.2, 0.03)
        if k == 1:
            raw = str(after[-1].get("content", ""))
            ver = version_of(raw)
            if not ver or BODY_OLD not in clean_read(after[-1]):
                self.errors.append(f"write read mismatch: {raw[:150]}")
            op = {"id": "c1", "path": "checkout.py", "version": ver, "old_text": BODY_OLD, "new_text": BODY_NEW}
            return (call_chunks("w2", "edit", {"ops": [op]}, "Updating `checkout.py`."),
                    "tool_calls", 1.3, 0.06)
        if k == 2:
            if ADDED_DIFF_LINE not in clean_read(after[-1]):
                self.errors.append(f"checkout edit failed: {str(after[-1].get('content', ''))[:200]}")
            ops = [{"op": "read", "id": "r2", "path": "test_checkout.py"}]
            return call_chunks("w3", "files", {"ops": ops}), "tool_calls", 0.9, 0.03
        if k == 3:
            raw = str(after[-1].get("content", ""))
            tv = version_of(raw)
            if not tv or TEST_OLD_BLOCK not in clean_read(after[-1]):
                self.errors.append(f"test read mismatch: {raw[:200]}")
            op = {"id": "t1", "path": "test_checkout.py", "version": tv,
                  "old_text": TEST_OLD_BLOCK, "new_text": TEST_NEW_BLOCK}
            return call_chunks("w4", "edit", {"ops": [op]}, "Updating the $50 test and adding 2 boundary tests."), "tool_calls", 1.1, 0.05
        if k == 4:
            if "test_save10_above_50_ships_free" not in clean_read(after[-1]):
                self.errors.append("test edit failed")
            return (call_chunks("w5", "shell", {"command": TEST_CMD, "timeout_ms": 20000}, "Running the updated tests."),
                    "tool_calls", 1.1, 0.03)
        out = str(after[-1].get("content", ""))
        self.final_tests, ok = ran_ok(out)
        if not ok or self.final_tests != 5:
            self.errors.append(f"expected 5 passing tests, got {self.final_tests}")
        report = (
            "Updated `checkout.py` and `test_checkout.py`.\n"
            f"Tests: {self.final_tests} ran, {'all passed (OK)' if ok else 'FAILED'}."
        )
        return text_chunks(report, 32), "stop", 0.4, 0.06

    def pro(self, tools: list) -> tuple[list[dict], str, float, float]:
        k = len(tools)
        if k == 0:
            task = (f"Investigate SAVE10 shipping on a $50 cart. Shop rule: {RULE_TEXT}. "
                    f"Read checkout.py, reproduce with `{FIX_CMD}`, and run `{TEST_CMD}`. Do not edit files.")
            return (call_chunks("p1", "worker", {"task": task, "mode": "read_only"},
                                "I’ll ask **Flash** to reproduce the $5 charge and check the tests."),
                    "tool_calls", 0.5, 0.03)
        first = str(tools[0].get("content", ""))
        m = re.search(r"\[agent_id=([A-Za-z0-9_]+)\]", first)
        aid = m.group(1) if m else ""
        if k == 1:
            if not aid or is_error(first):
                self.errors.append(f"manager missing agent_id: {first[:150]}")
            lead = (
                "The discount drops the cart to **$45**, so checkout adds **$5** shipping. "
                "All three tests pass because one expects that charge.\n\n"
                "I’ll have **Flash** check the $50 threshold *before* the discount and test both sides of it."
            )
            task = (
                "In checkout.py make free shipping check pre-discount subtotal >= FREE_SHIP_MIN (5000). "
                "In test_checkout.py replace test_save10_at_50_charged_shipping with tests asserting "
                "shipping/total (0,4500) for quote(5000,'SAVE10'), (500,4999) for quote(4999,'SAVE10'), "
                f"and (0,4501) for quote(5001,'SAVE10'). Then run `{TEST_CMD}`."
            )
            return call_chunks("p2", "worker", {"task": task, "mode": "write", "resume": aid}, lead), "tool_calls", 0.9, 0.025
        if k == 2:
            rep = str(tools[-1].get("content", ""))
            if is_error(rep) or self.errors or "all passed (OK)" not in rep:
                self.errors.append(f"write report failed: {rep[:200]}")
                return text_chunks(f"Flash's fix did not pass verification:\n{rep[:260]}", 26), "stop", 0.3, 0.05
            return (call_chunks("p3", "files", {"ops": [{"op": "read", "id": "v1", "path": "checkout.py"}]},
                                "I’ll check the diff and rerun the tests."),
                    "tool_calls", 1.4, 0.03)
        if k == 3:
            if BODY_NEW not in clean_read(tools[-1]):
                self.errors.append("manager read-back did not match fixed code")
            return call_chunks("p4", "shell", {"command": TEST_CMD, "timeout_ms": 20000}), "tool_calls", 1.1, 0.03
        if k == 4:
            n, ok = ran_ok(str(tools[-1].get("content", "")))
            self.final_tests = n
            if not ok or n != 5:
                self.errors.append(f"manager test rerun failed: n={n}")
            return call_chunks("p5", "shell", {"command": CASES_CMD, "timeout_ms": 20000}), "tool_calls", 1.0, 0.03
        try:
            after = parse_cases(str(tools[-1].get("content", "")))
        except ValueError:
            after = {}
        b, a = self.before_cases, after

        cases_ok = cases_match(b, EXPECTED_BEFORE) and cases_match(a, EXPECTED_AFTER)
        if self.errors or self.final_tests != 5 or not cases_ok:
            self.errors.append(f"final verification failed: cases_ok={cases_ok} tests={self.final_tests}")
            return text_chunks(f"Verification incomplete.\n{str(tools[-1].get('content', ''))[:200]}", 26), "stop", 0.2, 0.03

        header = f"{'Cart':<8}{'Shipping (before → after)':<29}{'Total paid (before → after)'}"
        rows = [header]
        for s in (4999, 5000, 5001):
            sh = f"{money(b[s]['shipping_cents'])} → {money(a[s]['shipping_cents'])}"
            tot = f"{money(b[s]['total_cents'])} → {money(a[s]['total_cents'])}"
            rows.append(f"{money(s):<8}{sh:<29}{tot}")
        summary = (
            "**A $50 cart now ships free with SAVE10. You pay $45.**\n"
            "```diff\n"
            "-    shipping = 0 if discounted >= FREE_SHIP_MIN else SHIPPING_FEE\n"
            "+    shipping = 0 if subtotal >= FREE_SHIP_MIN else SHIPPING_FEE\n"
            "```\n"
            "Here’s what changed at the $50 cutoff:\n"
            "```text\n" + "\n".join(rows) + "\n```\n"
            f"**{self.final_tests}/{self.final_tests} tests passed** · Added coverage one cent below and above $50."
        )
        # Stream over ~1.5s then hold.
        return text_chunks(summary, 26), "stop", 0.2, 0.045


class MockHandler(BaseHTTPRequestHandler):
    story: Story | None = None

    def log_message(self, fmt: str, *args: object) -> None:
        pass

    def do_POST(self) -> None:
        try:
            self._handle_post()
        except Exception as exc:
            import traceback
            traceback.print_exc()
            payload = json.dumps({"error": {"message": f"demo script error: {exc}"}}).encode()
            self.send_response(500)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    def _handle_post(self) -> None:
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        story = type(self).story
        assert story is not None
        msgs = body.get("messages", [])
        if body.get("model") == "Flash":
            user_idx = max(i for i, m in enumerate(msgs) if m.get("role") == "user")
            is_write = "[mode=write]" in str(msgs[user_idx].get("content", ""))
            after = [m for m in msgs[user_idx + 1:] if m.get("role") == "tool"]
            deltas, finish, pre, step = story.flash(after, is_write)
        else:
            tools = [m for m in msgs if m.get("role") == "tool"]
            deltas, finish, pre, step = story.pro(tools)
        self._sse(deltas, finish, pre, step)

    def _sse(self, deltas: list[dict], finish: str, pre: float, step: float) -> None:
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        time.sleep(pre)
        for d in deltas:
            chunk = {"id": "demo", "object": "chat.completion.chunk", "created": 1, "model": "demo",
                     "choices": [{"index": 0, "delta": d, "finish_reason": None}]}
            self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
            self.wfile.flush()
            time.sleep(step)
        for tail in (
            {"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]},
            {"choices": [], "usage": {"prompt_tokens": 1500, "completion_tokens": 140}},
        ):
            self.wfile.write(f"data: {json.dumps({'id': 'demo', 'object': 'chat.completion.chunk', **tail})}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def write_fixture(root: Path, port: int) -> tuple[Path, Path]:
    ws, cfg = root / "projects" / "shop", root / "cfg"
    for d in (ws, cfg, root / "xdg"):
        d.mkdir(parents=True, exist_ok=True)
    (ws / "checkout.py").write_text(CHECKOUT_OLD, encoding="utf-8")
    (ws / "test_checkout.py").write_text(TESTS_OLD, encoding="utf-8")
    (cfg / "core.toml").write_text(
        '[core]\ndefault_model = "demo/Pro"\npolicy_mode = "workspace_auto"\nlog_level = "warn"\n'
        '[models]\nauto_update = false\n[web_search]\nmode = "off"\n'
        '[hybrid]\nmanager = "demo/Pro"\nworker = "demo/Flash"\n', encoding="utf-8")
    (cfg / "providers.toml").write_text(
        f'[providers.demo]\nbase_url = "http://127.0.0.1:{port}/v1"\napi_key = "local-mock-only"\n'
        'default_protocol = "chat_completions"\nmodels = ["Pro", "Flash"]\n', encoding="utf-8")
    (cfg / "tui.toml").write_text(
        '[ui]\nlanguage = "en"\nmax_reading_width = 85\nreading_alignment = "center"\n'
        'starfield = true\nanimations = true\nshow_context_usage = false\n', encoding="utf-8")
    return ws, cfg


def run_vela(check: bool = False, timeout: float = 90.0) -> int:
    MockHandler.story = None
    server = ThreadingHTTPServer(("127.0.0.1", 0), MockHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory(prefix="vela-demo-") as tmp:
            root = Path(tmp)
            ws, cfg = write_fixture(root, server.server_address[1])
            env = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "LANG": os.environ.get("LANG", "C.UTF-8"),
                "HOME": str(root), "XDG_CONFIG_HOME": str(root / "xdg"),
                "COLORTERM": "truecolor", "NO_PROXY": "127.0.0.1,localhost",
            }
            # Baseline must pass 3 tests and produce the expected buggy shipping via real subprocess.
            pre = subprocess.run(shlex.split(TEST_CMD), cwd=ws, env=env, capture_output=True, text=True)
            pre_n, pre_ok = ran_ok(pre.stdout + pre.stderr)
            assert pre.returncode == 0 and pre_ok and pre_n == 3, f"baseline tests invalid: {pre.stderr}"
            before_cases = run_cases_in(ws, env)
            assert cases_match(before_cases, EXPECTED_BEFORE), before_cases
            MockHandler.story = Story(before_cases)

            bin_path = os.environ.get("VELA_DEMO_BIN") or str(
                Path(__file__).resolve().parent.parent / "target" / "debug" / "vela-tui")
            cmd = [bin_path, "--core-config", str(cfg / "core.toml"), "--tui-config", str(cfg / "tui.toml"),
                   "--session-db", str(root / "s.db"), "--ephemeral"]
            if not check:
                return subprocess.run(cmd, cwd=ws, env=env).returncode

            master, slave = pty.openpty()
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 108, 0, 0))
            proc = subprocess.Popen(cmd, cwd=ws, env=env, stdin=slave, stdout=slave, stderr=slave)
            os.close(slave)
            buf = b""

            def pump(seconds: float) -> None:
                nonlocal buf
                end = time.monotonic() + seconds
                while time.monotonic() < end:
                    if select.select([master], [], [], max(0.01, end - time.monotonic()))[0]:
                        try:
                            data = os.read(master, 65536)
                        except OSError:
                            return
                        if not data:
                            return
                        buf += data

            try:
                pump(2.5)
                os.write(master, PROMPT.encode())
                time.sleep(0.4)
                os.write(master, b"\r")
                deadline, found, text = time.monotonic() + timeout, False, ""
                while time.monotonic() < deadline:
                    pump(0.5)
                    text = re.sub(r"\x1b\[[0-9;?]*[a-zA-Z]", "", buf.decode("utf-8", errors="ignore"))
                    if re.search(r"5/5\s+tests passed|did not pass|Verification incomplete", text):
                        pump(3.0)
                        found = True
                        break
                if not found:
                    raise SystemExit(f"selftest timed out:\n{text[-1500:]}")
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
                os.close(master)

            st = MockHandler.story
            assert st is not None
            post = subprocess.run(shlex.split(TEST_CMD), cwd=ws, env=env, capture_output=True, text=True)
            post_n, post_ok = ran_ok(post.stdout + post.stderr)
            assert post.returncode == 0 and post_ok and post_n == 5, post.stderr
            post_cases = run_cases_in(ws, env)
            assert cases_match(before_cases, EXPECTED_BEFORE) and cases_match(post_cases, EXPECTED_AFTER), (
                before_cases, post_cases
            )
            assert st.before_cases == before_cases and not st.errors, st.errors
            print(f"SELFTEST OK: tests {st.initial_tests} -> {st.final_tests}; "
                  f"5000 total {st.before_cases[5000]['total_cents']} -> 4500; 5001 -> 4501.")
            return 0
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def main() -> None:
    args = sys.argv[1:]
    sys.exit(run_vela(bool(args) and args[0] in ("--selftest", "selftest")))


if __name__ == "__main__":
    main()
