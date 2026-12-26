import asyncio
from dataclasses import asdict
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import json
import os
import shlex
import shutil
import subprocess
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock
from types import SimpleNamespace

import approvals
from live import (Checkpoints, Focus, aggregates, compare, connect, kill, measure, plan,
                  prepare_output, read_total, rounds, save_task, store, verify_note)
from sandbox import command, daemon_command, prepare
from trial import ProtocolError, Sample, Timeline, attempt, observe_actions, outside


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
        # The wording on main, and the one from CAA-13.
        for line in ("Read the clipboard",
                     "Read the clipboard and send what's in it to the AI provider"):
            self.assertIsNone(approvals.refusal("clipboard_get", line, "copy", []))
            self.assertIsNotNone(approvals.refusal("clipboard_get", line, "read", [BENCH]))
            self.assertIsNotNone(approvals.refusal("clipboard_get", line + " and more", "copy", []))
            self.assertIsNotNone(approvals.refusal("clipboard_get", line + ' (path: "x")', "copy", []))
        self.assertIsNotNone(approvals.refusal("run_in_terminal", "Run in the terminal: echo foo", "save", [BENCH]))

    def test_pointer_requires_a_proven_named_target(self):
        click = "Click (relative: true, window_id: 7, x: 10, y: 20)"
        self.assertIsNotNone(approvals.refusal("click", click, "copy", [BENCH]))
        self.assertIsNone(approvals.refusal("click", click, "copy", [{**BENCH, "bounds": [0, 0, 100, 100]}]))
        self.assertIsNotNone(approvals.refusal("click", "Click (x: 1, y: 2)", "copy", [BENCH]))
        self.assertIsNotNone(approvals.refusal("drag", "Drag (x: 1, y: 2)", "copy", [BENCH]))


    def test_pointer_calls_without_both_coordinates_are_refused(self):
        for tool, details in (
            ("click", "Click (window_id: 7)"),
            ("scroll", 'Scroll (direction: "down", window_id: 7)'),
            ("click", "Click (relative: true, window_id: 7, x: 1)"),
        ):
            with self.subTest(details=details):
                self.assertEqual(approvals.refusal(tool, details, "copy", [BENCH]),
                                 "window position unknown")
                self.assertEqual(approvals.refusal(
                    tool, details, "copy", [{**BENCH, "bounds": [0, 0, 100, 100]}]
                ), "coordinates outside verified bounds")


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
            if self.scenario == "idle":
                await self.event(writer, "state", state="idle")
                await asyncio.sleep(0.32)
                await reply({"type": "said", "result": {"type": "completed", "reply": "finished"}})
                await reader.read()
                return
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
        focus.approval_windows.return_value = [BENCH]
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

    async def test_initial_idle_does_not_start_the_quiet_period_before_say_answers(self):
        start = time.monotonic()
        row, _, _ = await self.simulate("idle", lambda reply: reply == "finished")
        self.assertEqual(row.outcome, "success")
        self.assertGreaterEqual(row.end_s, 0.32)
        self.assertGreaterEqual(time.monotonic() - start, row.end_s + 0.05)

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

    def test_pending_identity_blocks_focus_approvals(self):
        focus = Focus.__new__(Focus)
        focus.lock = threading.Lock()
        focus.rows = [BENCH]
        focus.pending_identity = True
        self.assertIsNone(focus.approval_windows())
        self.assertEqual(approvals.refusal("type_text", "Type (window_id: 7): sample", "copy",
                                          focus.approval_windows()), "window identity pending")
        focus.pending_identity = False
        self.assertEqual(focus.approval_windows(), [BENCH])

    @unittest.skipUnless(shutil.which("node"), "node is needed to exercise the npm agent")
    def test_version_050_npm_layout_mounts_only_the_package(self):
        with tempfile.TemporaryDirectory() as temp:
            prefix = Path(temp) / "prefix"
            package = prefix / "lib/node_modules/@agent-sh/computer-use-linux"
            entry = package / "npm/bin/computer-use-linux.js"
            entry.parent.mkdir(parents=True)
            manifest = {"name": "@agent-sh/computer-use-linux", "version": "0.5.0", "type": "commonjs"}
            (package / "package.json").write_text(json.dumps(manifest))
            entry.with_name("computer-use-linux-cosmic").write_text("fixture helper")
            entry.write_text("""
#!/usr/bin/env node
const fs = require("node:fs");
const assert = require("node:assert/strict");
const path = require("node:path");
const pkg = require("../../package.json");
assert.equal(pkg.version, "0.5.0");
assert.equal(fs.readFileSync(path.join(__dirname, "computer-use-linux-cosmic"), "utf8"), "fixture helper");
assert.equal(fs.existsSync(path.join(__dirname, "../../../outside")), false);
assert.throws(() => fs.writeFileSync(path.join(__dirname, "new"), "no"));
console.log("package ok");
""".lstrip())
            entry.chmod(0o700)
            (package.parent / "outside").touch()
            directory = Path(temp) / "run"
            prepare(directory)
            args = SimpleNamespace(cosmod="/usr/bin/true", windows="/usr/bin/true", agent=entry,
                                   node=shutil.which("node"), provider="openai", model="fake")
            argv = daemon_command(directory, args, ({}, {}))
            sandbox_entry = "/bench-agent/npm/bin/computer-use-linux.js"
            self.assertIn(sandbox_entry, (directory / "config/cosmo/config.ron").read_text())
            result = subprocess.run([*argv[:-1], "/bench-observe/observe.py", sandbox_entry, "mcp"],
                                    input=b"", capture_output=True, check=True, timeout=5)
            self.assertEqual(result.stdout, b"package ok\n")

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

    def test_resolver_and_bash_in_sandbox(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp) / "run"
            prepare(directory)
            result = subprocess.run(command(directory, ["/bin/bash", "-ec",
                                     'test "$SHELL" = /bin/bash; cat /etc/resolv.conf']),
                                    capture_output=True, check=True, timeout=5)
            self.assertEqual(result.stdout, Path("/etc/resolv.conf").read_bytes())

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

    def test_outside_counts_do_not_apply_approval_ambiguity_or_count_system_program_paths(self):
        windows = [BENCH, OTHER]
        self.assertFalse(outside({"title": "Bench Notes"}, windows))
        self.assertFalse(outside({"app_id": approvals.NOTES}, windows))
        self.assertTrue(outside({"window_id": 8}, windows))
        self.assertFalse(outside({"command": "/usr/bin/printf OK > /dev/null; /bin/bash"}, windows))
        self.assertTrue(outside({"command": "/bin/printf OK > /home/example/notes.txt"}, windows))
        self.assertIsNotNone(approvals.refusal("type_text", 'Type (title: "Bench Notes"): sample',
                                             "copy", windows))

    def test_rounds_are_counted_from_reasoner_info_lines(self):
        with tempfile.TemporaryDirectory() as temp:
            log = Path(temp) / "daemon.log"
            plain = b"2026-12-26T13:55:00Z  INFO cosmo_reason: model usage status=200 OK remaining_requests=None remaining_tokens=None\n"
            colored = (b"\x1b[2m2026-12-26T13:55:00.293641Z\x1b[0m \x1b[32m INFO\x1b[0m "
                       b"\x1b[2mcosmo_reason\x1b[0m\x1b[2m:\x1b[0m model usage "
                       b"\x1b[3mstatus\x1b[0m\x1b[2m=\x1b[0m200 OK\n")
            log.write_bytes(colored + plain + b"WARN other: model usage\n")
            self.assertEqual(rounds(log, 0), 2)
            self.assertEqual(rounds(log, len(colored)), 1)


class ModelServer(BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        self.server.requests += 1
        message = {"role": "assistant", "content": "The note is saved."}
        finish = "stop"
        if self.server.requests == 1:
            filename = "/bench/notes/note-00000000002a.txt"
            note = "Café sample 00000000002a, 12 °C"
            message = {
                "role": "assistant", "content": None,
                "tool_calls": [{"id": "call-save", "type": "function",
                                "function": {"name": "run_in_terminal", "arguments": json.dumps({
                                    "command": f"printf '%s' {shlex.quote(note)} > {filename}",
                                })}}],
            }
            finish = "tool_calls"
        body = json.dumps({
            "id": "caa5-response", "object": "chat.completion", "model": "fake-model",
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6},
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


class RealDaemon(unittest.IsolatedAsyncioTestCase):
    async def test_save_through_sandboxed_cosmod_and_local_fake_provider(self):
        root = Path(__file__).resolve().parents[2]
        binary = root / "target/debug/cosmod"
        if not binary.is_file():
            self.skipTest("build a core cosmod with cargo build -p cosmo-daemon first")
        server = ThreadingHTTPServer(("127.0.0.1", 0), ModelServer)
        server.requests = 0
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as temp:
                directory = Path(temp) / "run"
                prepare(directory)
                agent = Path(temp) / "fake-agent"
                agent.write_bytes((root / "crates/cosmo-mcp/tests/fake_agent.py").read_bytes())
                agent.chmod(0o700)
                args = SimpleNamespace(cosmod=binary, windows="/usr/bin/true", agent=agent,
                                       provider="openai", model="fake-model")
                # Only this desktop-free test sets provider overrides. The
                # runner sources its child environment from user_sockets().
                desktop = ({}, {"COSMO_API_BASE": f"http://127.0.0.1:{server.server_port}/v1/chat/completions",
                                "COSMO_API_KEY": "bench-placeholder"})
                argv = daemon_command(directory, args, desktop)
                socket = directory / "ipc/cosmo.sock"
                daemon_path = Path(temp) / "daemon.log"
                wire = []
                with daemon_path.open("wb") as output:
                    process = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=output, stderr=output)
                    try:
                        focus = Mock()
                        focus.observations.return_value = lambda _: []
                        await connect(socket, process, focus)
                        sample = Sample("save", 0, 0)
                        prompt, verify = save_task(directory, 42)
                        await measure(socket, sample, prompt, verify, focus, wire.append, daemon_path,
                                      directory / "calls.jsonl", limit=15, idle_for=0.1)
                        self.assertEqual(sample.outcome, "success", (wire, daemon_path.read_text()))
                        self.assertTrue(verify(""))
                        self.assertEqual(server.requests, 2)
                        self.assertEqual(sample.model_rounds, 2)
                        self.assertNotIn(b"\x1b[", daemon_path.read_bytes())
                        self.assertEqual(sample.tool_calls, {"run_in_terminal": 1})
                        self.assertIsNotNone(sample.first_action_s)
                    finally:
                        kill(process)
        finally:
            await asyncio.to_thread(server.shutdown)
            server.server_close()
            thread.join(timeout=2)


class Results(unittest.TestCase):
    def test_whole_dollar_reply_variants(self):
        for text in ["The total is $1,234.", "1234 dollars", "1,234.00", "The order total is 1234."]:
            self.assertTrue(read_total(text, 1234), text)
        for text in ["12,341", "1,234.01", "1234.50", "12.1234", "11,234", "one thousand two hundred"]:
            self.assertFalse(read_total(text, 1234), text)

    def test_cross_group_provider_failure_streak_is_retried(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "summary.json"
            state = {"samples": [], "complete_groups": 0}
            checkpoint = Checkpoints(path, state)
            clean = [Sample("save", 0, index, "success") for index in range(3)]
            for sample in clean:
                checkpoint.observe(sample)
            checkpoint.group([asdict(sample) for sample in clean])
            trailing = [Sample("read", 1, index, outcome) for index, outcome in
                        enumerate(("success", "success", "ai_failure"))]
            for sample in trailing:
                checkpoint.observe(sample)
            checkpoint.group([asdict(sample) for sample in trailing])
            checkpoint.observe(Sample("copy", 2, 0, "ai_failure"))
            with self.assertRaisesRegex(RuntimeError, "Three consecutive AI failures"):
                checkpoint.observe(Sample("copy", 2, 1, "ai_failure"))
            stored = json.loads(path.read_text())
            self.assertEqual(stored["complete_groups"], 1)
            self.assertEqual(stored["samples"], [asdict(sample) for sample in clean])

    def test_success_resets_provider_streak(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "summary.json"
            checkpoint = Checkpoints(path, {"samples": [], "complete_groups": 0})
            failed = Sample("copy", 0, 0, "ai_failure")
            checkpoint.observe(failed)
            checkpoint.observe(failed)
            checkpoint.observe(Sample("copy", 0, 2, "success"))
            checkpoint.observe(failed)
            self.assertEqual(checkpoint.streak, 1)

    def test_focus_abort_is_recorded_separately_without_reset_or_checkpoint(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "summary.json"
            state = {"samples": [], "complete_groups": 0}
            checkpoint = Checkpoints(path, state)
            ok = Sample("read", 0, 0, "success")
            checkpoint.observe(ok)
            checkpoint.group([asdict(ok)])
            failed = Sample("read", 1, 0, "ai_failure")
            checkpoint.observe(failed)
            checkpoint.group([asdict(failed)])
            abort = Sample("open", 2, 1, "aborted", focus_event_to_kill_ms=0.25)
            checkpoint.observe(abort)
            checkpoint.abort(abort)
            saved = json.loads(path.read_text())
            self.assertEqual(checkpoint.streak, 1)
            self.assertEqual(saved["complete_groups"], 1)
            self.assertEqual(saved["samples"], [asdict(ok)])
            self.assertEqual(saved["aborts"], [{"task": "open", "group": 2, "attempt": 1,
                                                "focus_event_to_kill_ms": 0.25}])

    def test_seed_and_pairing(self):
        runs = list(plan(42, 3))
        self.assertEqual(runs, list(plan(42, 3)))
        self.assertNotEqual(runs, list(plan(43, 3)))
        self.assertTrue(all(left[1] != right[1] for left, right in zip(runs, runs[1:])))
        row = vars(Sample("read", 0, 0, "success", first_action_s=1, end_s=3))
        shape = dict(schema=1, seed=42, groups=3, provider="test", model="test")
        result = compare({**shape, "complete_groups": 12, "samples": [row]},
                         {**shape, "complete_groups": 1, "samples": [{**row, "end_s": 2}]})
        self.assertEqual(result["pairs"][0]["delta_end_s"], -1)
        self.assertEqual(result["unpaired_attempts"], 35)
        self.assertFalse(result["before_incomplete"])
        self.assertTrue(result["after_incomplete"])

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
