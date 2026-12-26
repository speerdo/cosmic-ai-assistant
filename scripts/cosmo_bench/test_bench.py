import asyncio
from pathlib import Path
import json
import os
import shlex
import subprocess
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock

import approvals
from live import Focus, aggregates, compare, kill, plan, prepare_output, rounds, store, verify_note
from sandbox import command, prepare
from trial import ProtocolError, Sample, Timeline, attempt, observe_actions


BENCH = {"handle": 1, "id": 7, "app": approvals.NOTES, "active": True}
OTHER = {"handle": 2, "id": 8, "app": "example.Other", "active": False}


class Approvals(unittest.TestCase):
    def test_exact_fixture_and_focused_input_can_use_any_text(self):
        for details in ("Type (window_id: 7): café", "Type: the wrong code",
                        "Type (window_id: 7): ⟨4 spaces⟩test"):
            with self.subTest(details=details):
                self.assertIsNone(approvals.refusal("type_text", details, "copy", [BENCH, OTHER]))

    def test_escaped_or_unknown_details_never_turn_into_an_approval(self):
        for details in ("type: test", "Type (window_id: 7, extra: 1): test",
                        "Type (window_id:  7): test", "Type: \n", "Type: ⟨newline⟩",
                        "Type (window_id: 7, window_id: 8): test", "Type: ⟨U+0041⟩",
                        "Type (window_id: 7): ⟨3 spaces⟩test"):
            with self.subTest(details=details):
                self.assertIsNotNone(approvals.refusal("type_text", details, "copy", [BENCH]))

    def test_target_refusals(self):
        for details, reason in (
            ("Type (window_id: 8): test", "window outside bench or ambiguous"),
            ("Type (terminal_pid: 11): test", "terminal selector"),
            ("Type: test", "no focused bench window"),
        ):
            self.assertEqual(approvals.refusal("type_text", details, "copy",
                                               [{**BENCH, "active": False}, OTHER]), reason)
        self.assertEqual(approvals.refusal("type_text", "Type: test", "copy", []),
                         "no focused bench window")
        self.assertIsNone(approvals.refusal("type_text", "Type (window_id: 7): test", "copy",
                                           [{**BENCH, "active": False}]))

    def test_hotkeys_and_clipboard_are_limited(self):
        for key in ("Super+A", "Ctrl+Alt+Delete", "Ctrl+Option+X", "F2", "printscreen", "AudioPlay"):
            self.assertEqual(approvals.refusal("press_key", f"Press: {key}", "copy", [BENCH]), "key not allowed")
        for key in ("Ctrl+Shift+C", "Return"):
            self.assertIsNone(approvals.refusal("press_key", f"Press: {key}", "copy", [BENCH]))
        self.assertIsNone(approvals.refusal("clipboard_get", "Read the clipboard", "copy", []))
        self.assertIsNotNone(approvals.refusal("clipboard_get", "Read the clipboard", "read", [BENCH]))
        self.assertIsNotNone(approvals.refusal("run_in_terminal", "Run in the terminal: echo foo", "save", [BENCH]))

    def test_pointer_requires_a_proven_named_target(self):
        click = "Click (relative: true, window_id: 7, x: 10, y: 20)"
        self.assertIsNotNone(approvals.refusal("click", click, "copy", [BENCH]))
        self.assertIsNone(approvals.refusal("click", click, "copy", [{**BENCH, "bounds": [0, 0, 100, 100]}]))
        self.assertIsNotNone(approvals.refusal("click", "Click (x: 1, y: 2)", "copy", [BENCH]))
        self.assertIsNotNone(approvals.refusal("drag", "Drag (x: 1, y: 2)", "copy", [BENCH]))


class FakeDaemon:
    def __init__(self, scenario):
        self.scenario = scenario
        self.hold = None
        self.state = "idle"
        self.say = None
        self.commands = []

    async def client(self, reader, writer):
        try:
            payload = json.loads(await reader.readline())
            cmd = payload["cmd"]
            self.commands.append(cmd["type"])

            async def reply(data):
                await self.packet(writer, {"kind": "response", "id": payload["id"], "response": data})

            if cmd["type"] == "status":
                await reply({"type": "status", "state": self.state,
                             "pending_holds": [self.hold] if self.hold else []})
                return
            if cmd["type"] in ("confirm", "cancel"):
                executed = cmd["type"] == "confirm"
                self.hold = None
                await self.event(self.say, "hold_resolved", token="one", executed=executed)
                if executed and self.scenario == "carry":
                    self.state = "acting"
                    await self.event(self.say, "state", state=self.state)
                    # Long enough that exiting on Confirm instead of idle fails.
                    asyncio.get_running_loop().call_later(0.08, self.carry)
                else:
                    self.state = "idle"
                    await self.event(self.say, "state", state="idle")
                outcome = {"type": "executed"} if executed else {}
                await reply({"type": cmd["type"], "outcome": outcome})
                return
            self.say = writer
            self.state = "thinking"
            await self.event(writer, "state", state=self.state)
            await self.event(writer, "brand_new_event", title="PRIVATE WINDOW")
            if self.scenario == "timeout":
                await reader.read()
                return
            if self.scenario in ("carry", "approved", "refused", "old"):
                self.state = "waiting"
                self.hold = {"token": "one", "action": "type_text",
                             "details": "Type (window_id: 8): nope" if self.scenario == "refused" else
                             "Type (window_id: 7): synthetic"}
                if self.scenario == "old":
                    self.hold.pop("details")
                await self.event(writer, "held", **self.hold)
            else:
                await self.event(writer, "tool_started", tool="type_text", args='{"text":"SECRET INPUT"}')
                await self.event(writer, "usage", prompt_tokens=4, completion_tokens=2)
                self.state = "idle"
                await self.event(writer, "state", state="idle")
            if self.scenario == "failure":
                await self.event(writer, "ai_failure", reason="private details")
            result = {
                "type": "failed" if self.scenario == "failure" else "completed",
                "reply": "PRIVATE REPLY" if self.scenario == "success" else "",
                "held": [self.hold] if self.hold else [],
            }
            await reply({"type": "said", "result": result})
            await reader.read()
        finally:
            writer.close()
            await writer.wait_closed()

    @staticmethod
    async def packet(writer, payload):
        writer.write(json.dumps(payload).encode() + b"\n")
        await writer.drain()

    async def event(self, writer, event_type, **fields):
        await self.packet(writer, {"kind": "event", "event": {"type": event_type, **fields}})

    def carry(self):
        self.state = "idle"
        self.say.write(b'{"kind":"event","event":{"type":"reply","text":"FINISHED"}}\n')
        self.say.write(b'{"kind":"event","event":{"type":"state","state":"idle"}}\n')


class Wire(unittest.IsolatedAsyncioTestCase):
    async def simulate(self, scenario, verify):
        daemon = FakeDaemon(scenario)
        focus = Mock()
        focus.windows.return_value = [BENCH]
        log = []
        with tempfile.TemporaryDirectory() as temp:
            socket = Path(temp) / "cosmo.sock"
            server = await asyncio.start_unix_server(daemon.client, socket)
            async with server:
                row = await attempt(socket, Sample("copy", 0, 0), "PRIVATE TASK",
                                    verify, focus, log.append, limit=1 if scenario != "timeout" else 0.12,
                                    idle_for=0.05)
        return row, daemon.commands, log

    async def test_success_and_unknown_event_and_public_summary(self):
        row, commands, log = await self.simulate("success", lambda reply: reply == "PRIVATE REPLY")
        self.assertEqual(row.outcome, "success")
        self.assertEqual(row.prompt_tokens, 4)
        self.assertEqual(row.tool_calls, {})
        self.assertEqual(commands.count("say"), 1)
        public = json.dumps({"row": vars(row), "aggregate": aggregates([vars(row)])})
        for private in ("PRIVATE WINDOW", "SECRET INPUT", "PRIVATE TASK", "PRIVATE REPLY"):
            self.assertIn(private, json.dumps(log))
            self.assertNotIn(private, public)

    async def test_hold_approved_but_did_not_continue(self):
        row, commands, _ = await self.simulate("approved", lambda _: False)
        self.assertEqual(row.outcome, "stopped_after_approval")
        self.assertEqual(commands.count("confirm"), 1)

    async def test_refused_hold(self):
        row, commands, _ = await self.simulate("refused", lambda _: False)
        self.assertEqual(row.outcome, "gave_up")
        self.assertEqual(row.outside_targets, 1)
        self.assertEqual(commands.count("cancel"), 1)
        self.assertNotIn("confirm", commands)

    async def test_missing_details(self):
        with self.assertRaisesRegex(ProtocolError, "without details"):
            await self.simulate("old", lambda _: False)

    async def test_carry_uses_follow_up_reply_and_idle(self):
        row, commands, _ = await self.simulate("carry", lambda reply: reply == "FINISHED")
        self.assertEqual(row.outcome, "success")
        self.assertEqual(commands.count("say"), 1)

    async def test_timeout(self):
        row, _, _ = await self.simulate("timeout", lambda _: True)
        self.assertEqual(row.outcome, "timeout")

    async def test_ai_failure(self):
        row, _, _ = await self.simulate("failure", lambda _: False)
        self.assertEqual(row.outcome, "ai_failure")


class Safety(unittest.TestCase):
    def test_focus_guard_kills_on_outside_activation(self):
        focus = Focus.__new__(Focus)
        focus.lock = threading.Lock()
        focus.daemon = Mock()
        focus.daemon.poll.return_value = None
        focus.initial = set()
        focus.failure = focus.kill_ms = None
        focus.attempting = True
        focus.check_window(BENCH, time.monotonic())
        focus.daemon.kill.assert_not_called()
        focus.check_window({**OTHER, "active": True}, time.monotonic())
        focus.daemon.kill.assert_called_once()
        self.assertLess(focus.kill_ms, 100)

    def test_file_success_allows_exact_content_or_one_linebreak(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "sample.txt"
            for content, valid in (("café", True), ("café\n", True), ("café\n\n", False)):
                path.write_text(content)
                self.assertEqual(verify_note(path, "café"), valid)
            path.unlink()
            os.mkfifo(path)
            self.assertFalse(verify_note(path, "café"))
            path.unlink()
            path.symlink_to("/dev/null")
            self.assertFalse(verify_note(path, "café"))
            with tempfile.TemporaryDirectory() as outside:
                Path(outside, "note.txt").write_text("café")
                link = Path(temp) / "notes"
                link.symlink_to(outside)
                self.assertFalse(verify_note(link / "note.txt", "café"))

    def test_real_home_is_hidden_and_bench_writable(self):
        with tempfile.TemporaryDirectory() as temp, tempfile.TemporaryDirectory(dir=Path.home()) as home:
            directory = Path(temp) / "run"
            prepare(directory)
            marker = Path(home) / "marker"
            marker.write_text("host")
            shell = f'''
                set -eu
                if test -r {shlex.quote(str(marker))}; then exit 42; fi
                if (printf changed > {shlex.quote(str(marker))}); then exit 43; fi
                printf bench > /bench/notes/result
                test -z "${{COSMO_API_KEY+x}}"
            '''
            subprocess.run(command(directory, ["/bin/sh", "-ec", shell]), capture_output=True,
                           check=True, timeout=5, env={**os.environ, "COSMO_API_KEY": "fake-test-value"})
            self.assertEqual(marker.read_text(), "host")
            self.assertEqual((directory / "notes/result").read_text(), "bench")

    def test_killing_bwrap_stops_detached_child_and_tmux(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp) / "run"
            prepare(directory)
            heartbeat = "while :; do echo x >> /bench/notes/heartbeat; sleep 0.03; done"
            shell = f'''
                set -eu
                tmux -S cosmo new-session -d -s bench
                setsid /bin/sh -c {shlex.quote(heartbeat)} &
                tmux -S cosmo has-session -t bench
                touch /bench/notes/ready
                wait
            '''
            process = subprocess.Popen(command(directory, ["/bin/sh", "-ec", shell]),
                                       stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            try:
                deadline = time.monotonic() + 5
                heartbeat_file = directory / "notes/heartbeat"
                while not (directory / "notes/ready").exists() or not heartbeat_file.exists():
                    if process.poll() is not None or time.monotonic() >= deadline:
                        self.fail("sandbox children did not start")
                    time.sleep(0.02)
                socket = str(directory / "cwd/cosmo")
                subprocess.run(["tmux", "-S", socket, "has-session", "-t", "bench"],
                               capture_output=True, timeout=2, check=True)
                kill(process)
                time.sleep(0.15)
                count = heartbeat_file.stat().st_size
                time.sleep(0.15)
                self.assertEqual(heartbeat_file.stat().st_size, count)
                result = subprocess.run(
                    ["tmux", "-S", str(directory / "cwd/cosmo"), "has-session", "-t", "bench"],
                    capture_output=True, timeout=2, check=False,
                )
                self.assertNotEqual(result.returncode, 0)
            finally:
                kill(process)
                process.stderr.close()


class Observation(unittest.TestCase):
    WRAPPERS = Path(__file__).resolve().with_name("wrappers")

    def test_mcp_proxy_preserves_all_input_and_a_large_reply(self):
        payload = b'{"jsonrpc":"2.0","method":"tools/call","params":{"name":"list_windows"}}\n'
        payload += bytes(range(256)) * 9000
        agent = [
            "/usr/bin/python3", "-c",
            "import sys; sys.stdout.buffer.write(sys.stdin.buffer.read() + b'x' * (2**20))",
        ]
        result = subprocess.run([self.WRAPPERS / "observe.py", *agent], input=payload,
                                capture_output=True, check=True, timeout=8)
        self.assertEqual(result.stdout, payload + b"x" * (2**20))

    def test_agent_exits_when_daemon_namespace_ends(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp) / "run"
            prepare(directory)
            (directory / "calls.jsonl").touch()
            worker = "while :; do echo x >> /bench/notes/lines; sleep 0.03; done"
            child = ["/bench-observe/observe.py", "/bin/sh", "-c", worker]
            process = subprocess.Popen(
                command(directory, child, {"/bench-observe": self.WRAPPERS}),
                stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            try:
                end = time.monotonic() + 5
                heartbeat = directory / "notes/lines"
                while not heartbeat.exists():
                    self.assertIsNone(process.poll())
                    self.assertLess(time.monotonic(), end)
                    time.sleep(0.02)
                kill(process)
                time.sleep(0.1)
                size = heartbeat.stat().st_size
                time.sleep(0.1)
                self.assertEqual(heartbeat.stat().st_size, size)
            finally:
                kill(process)
                process.stdin.close()

    def test_tmux_passes_args_and_exit_status_through(self):
        with tempfile.TemporaryDirectory() as temp:
            real = Path(temp) / "tmux"
            real.write_text("#!/usr/bin/python3\nimport json,sys\nprint(json.dumps(sys.argv[1:]))\nsys.exit(23)\n")
            real.chmod(0o700)
            args = ["-S", "cosmo", "send-keys", "-t", "bench", "café 'x'\n"]
            result = subprocess.run([self.WRAPPERS / "observe.py", "tmux", *args],
                                    env={**os.environ, "BENCH_TMUX": str(real)},
                                    capture_output=True, timeout=5, check=False)
            self.assertEqual(result.returncode, 23)
            self.assertEqual(json.loads(result.stdout), args)

    def test_observations_measure_actions_only_after_start(self):
        timeline = Timeline(started=10, stopped=20, actions=[18], waits=[(13, 14)])
        row = Sample("save", 0, 0, "success")
        observe_actions(row, timeline, [
            {"at": 9, "kind": "tmux", "tool": "send-keys"},
            {"at": 11, "kind": "agent", "tool": "list_windows"},
            {"at": 14, "kind": "agent", "tool": "type_text", "args": {"window_id": 8}},
            {"at": 16, "kind": "tmux", "tool": "send-keys", "args": {"command": "printf ok > /bench/notes/file.txt"}},
        ], lambda _: [BENCH, OTHER])
        self.assertEqual(row.outside_targets, 1)
        self.assertEqual(row.tool_calls, {"type_text": 1, "run_in_terminal": 1, "list_windows": 1})
        self.assertEqual(timeline.first(), 3)

    def test_rounds_are_counted_from_reasoner_info_lines(self):
        with tempfile.TemporaryDirectory() as temp:
            log = Path(temp) / "daemon.log"
            log.write_text("INFO cosmo_reason: model usage status=200 OK\n" * 2
                           + "WARN other: model usage\n")
            self.assertEqual(rounds(log, 0), 2)
            self.assertEqual(rounds(log, len(log.read_bytes().splitlines()[0]) + 1), 1)


class Results(unittest.TestCase):
    def test_seed_and_pairing(self):
        runs = list(plan(42, 3))
        self.assertEqual(runs, list(plan(42, 3)))
        self.assertNotEqual(runs, list(plan(43, 3)))
        self.assertTrue(all(left[1] != right[1] for left, right in zip(runs, runs[1:])))
        row = vars(Sample("read", 0, 0, "success", first_action_s=1, end_s=3))
        shape = dict(schema=1, seed=42, groups=3, provider="test", model="test")
        pairs = compare({**shape, "samples": [row]}, {**shape, "samples": [{**row, "end_s": 2}]})
        self.assertEqual(pairs[0]["delta_end_s"], -1)

    def test_resume_loads_only_checkpointed_groups(self):
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "results"
            options = Mock(output=output, resume=False, provider="test", model="test",
                           seed=42, groups=2, cosmic_version="test")
            path, data = prepare_output(options)
            data["complete_groups"] = 1
            store(path, data)
            (output / "group-001-incomplete").mkdir()
            options.resume = True
            resumed, data = prepare_output(options)
            self.assertEqual(resumed, path)
            self.assertEqual(data["complete_groups"], 1)
            options.seed = 43
            with self.assertRaisesRegex(RuntimeError, "differ"):
                prepare_output(options)


if __name__ == "__main__":
    unittest.main()
