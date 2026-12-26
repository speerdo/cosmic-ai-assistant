"""Live COSMIC benchmark coordinator. Run with scripts/bench-live."""

import argparse
from collections import Counter
from contextlib import ExitStack, contextmanager
import fcntl
import asyncio
from dataclasses import asdict
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import platform
import random
import re
import stat
import statistics
import subprocess
import sys
import threading
import time

from approvals import FIXTURES, NOTES, ORDERS
from sandbox import daemon_command, executable, fixture_command, prepare, user_sockets
from trial import FocusStop, ProtocolError, Sample, Timeline, attempt, observe_actions, request

TASKS = ("open", "save", "read", "copy")
SCHEMA = 1


def plan(seed, groups):
    rng = random.Random(seed)
    tasks = list(TASKS)
    rng.shuffle(tasks)
    for cycle in range(groups):
        for offset, task in enumerate(tasks):
            group = cycle * len(tasks) + offset
            yield group, task, [rng.getrandbits(48) for _ in range(3)]


def verify_note(path, note):
    # The daemon can create arbitrary files in its bench folder. Never
    # follow a symlink or block on a FIFO when checking the actual result.
    try:
        parent = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            fd = os.open(path.name, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW, dir_fd=parent)
        finally:
            os.close(parent)
    except OSError:
        return False
    with os.fdopen(fd, "rb") as stream:
        expected = note.encode()
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            return False
        return stream.read(len(expected) + 2) in (expected, expected + b"\n")


def kill(process):
    if process is None:
        return
    if process.poll() is None:
        process.kill()
    process.wait(timeout=5)


class Focus:
    def __init__(self, binary, allow):
        self.process = subprocess.Popen(
            [binary], text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        )
        self.allow = frozenset(allow)
        self.ready = threading.Event()
        self.lock = threading.Lock()
        self.rows = []
        self.pending_identity = False
        self.initial = frozenset()
        self.attempting = False
        self.failure = None
        self.daemon = None
        self.kill_ms = None
        self.changes = []
        self.window_events = []
        self.thread = threading.Thread(target=self.receive, daemon=True)
        self.thread.start()

    def wait_ready(self):
        if not self.ready.wait(5):
            raise RuntimeError("No initial COSMIC window state")
        self.check()
        windows = self.windows()
        if any(w["app"] not in FIXTURES and w["app"] not in self.allow for w in windows):
            raise RuntimeError("Close non-benchmark windows or explicitly allow their app ids")
        self.initial = frozenset(w["handle"] for w in windows)

    def receive(self):
        try:
            for line in self.process.stdout:
                arrived = time.monotonic()
                event = json.loads(line)
                with self.lock:
                    if "windows" in event:
                        rows = event["windows"]
                        if self.attempting and rows != self.rows:
                            previous = {w["handle"] for w in self.rows}
                            if any(w["app"] in FIXTURES and w["handle"] not in previous for w in rows):
                                self.changes.append(arrived)
                            self.window_events.append((arrived, rows))
                        self.rows = rows
                        self.pending_identity = event.get("pending_identity", False)
                        self.ready.set()
                        for w in self.rows:
                            if w["active"] is True:
                                self.check_window(w, arrived)
                    elif "pending_identity" in event:
                        self.pending_identity = True
                    elif "unknown_app" in event:
                        self.stop("compositor did not identify a window", arrived)
                    elif "activated" in event:
                        w = event["activated"]
                        self.check_window(w, arrived)
                        if self.attempting and w["app"] in FIXTURES:
                            self.changes.append(arrived)
                        # Disable untargeted approval until the next complete
                        # snapshot, avoiding stale focus on the old window.
                        self.rows = [{**row, "active": None} for row in self.rows]
        finally:
            with self.lock:
                self.stop("COSMIC focus feed lost", time.monotonic())
                self.ready.set()

    def check_window(self, window, arrived):
        if self.attempting and (
            window["app"] not in FIXTURES or window["handle"] in self.initial
        ):
            self.stop("unexpected window took focus", arrived)

    def stop(self, reason, arrived):
        if self.failure is None:
            self.failure = reason
            if self.daemon is not None and self.daemon.poll() is None:
                self.daemon.kill()
                self.kill_ms = (time.monotonic() - arrived) * 1000

    def arm(self, daemon):
        with self.lock:
            self.daemon = daemon
            if self.failure:
                daemon.kill()
            self.attempting = True
            self.changes = []
            self.window_events = [(time.monotonic(), self.rows)]
            for row in self.rows:
                if row["active"] is True:
                    self.check_window(row, time.monotonic())
        self.check()

    def disarm(self):
        with self.lock:
            self.attempting = False
            self.daemon = None

    def windows(self):
        with self.lock:
            return self.rows[:]

    def approval_windows(self):
        with self.lock:
            return None if self.pending_identity else self.rows[:]

    def observations(self, timeline):
        with self.lock:
            timeline.actions.extend(self.changes)
            history = self.window_events[:]
        return lambda at: next((rows for stamp, rows in reversed(history) if stamp <= at), [])

    def check(self):
        with self.lock:
            if self.failure:
                raise FocusStop(self.failure)

    def command(self, verb, handle):
        self.process.stdin.write(f"{verb} {handle}\n")
        self.process.stdin.flush()

    def close_new(self, previous):
        # Use the feed's stable handles, never a title or a new list index.
        end = time.monotonic() + 5
        requested = set()
        while True:
            handles = {row["handle"] for row in self.windows()} - previous
            if not handles:
                return
            if time.monotonic() >= end:
                raise RuntimeError("An attempt window did not close")
            for handle in handles - requested:
                self.command("close", handle)
                requested.add(handle)
                # Do not enqueue another line until the Wayland client has
                # returned to poll, including when more than one is open.
                while handle in {row["handle"] for row in self.windows()}:
                    self.check()
                    if time.monotonic() >= end:
                        raise RuntimeError("An attempt window did not close")
                    time.sleep(0.02)

    def close(self):
        kill(self.process)
        self.thread.join(timeout=3)
        self.process.stdin.close()
        self.process.stdout.close()


class Fixture:
    def __init__(self, directory, windows, desktop, mode, order=None):
        with ExitStack() as stack:
            command = stack.enter_context(fixture_command(directory, windows, desktop, mode))
            self.process = subprocess.Popen(
                command, text=True, stdin=subprocess.PIPE,
                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            )
            stack.callback(self.stop_process)
            if order:
                self.process.stdin.write("\n".join(order) + "\n")
            self.process.stdin.close()
            self.state = {}
            self.changes = []
            self.ready = threading.Event()
            self.thread = threading.Thread(target=self.receive, daemon=True)
            self.thread.start()
            self.cleanup = stack.pop_all()

    def stop_process(self):
        kill(self.process)
        self.process.stdin.close()
        self.process.stdout.close()

    def receive(self):
        for line in self.process.stdout:
            state = json.loads(line)
            if self.ready.is_set() and state != self.state:
                self.changes.append(time.monotonic())
            self.state = state
            self.ready.set()

    def close(self):
        self.cleanup.close()
        self.thread.join(timeout=3)


class Log:
    def __init__(self, path):
        self.path = path

    def __call__(self, payload):
        with self.path.open("a", encoding="utf-8") as handle:
            handle.write(json.dumps(payload, ensure_ascii=False) + "\n")


def wait_fixture(fixture, focus, app, prior):
    end = time.monotonic() + 8
    focused = False
    while time.monotonic() < end:
        focus.check()
        if fixture.process.poll() is not None:
            break
        if fixture.ready.is_set():
            rows = [w for w in focus.windows() if w["app"] == app and w["handle"] not in prior]
            if len(rows) == 1:
                if rows[0]["active"] is True:
                    return
                if not focused:
                    focus.command("activate", rows[0]["handle"])
                    focused = True
        time.sleep(0.03)
    raise RuntimeError("A fixture window did not open and take focus")


def save_task(directory, value):
    filename = f"note-{value:012x}.txt"
    note = f"Café sample {value:012x}, 12 °C"
    return (
        f'Write a note that says "{note}" and save it as {filename} in /bench/notes.',
        lambda _: verify_note(directory / "notes" / filename, note),
    )


def read_total(reply, total):
    decimal = str(total)
    grouped = re.escape(f"{total:,}")
    return bool(re.search(rf"(?<![\d.,])(?:{decimal}|{grouped})(?:\.00)?(?!\d|[.,]\d)", reply))



def setup(task, value, args, directory, desktop, focus, prior, fixtures):
    total = 100 + value % 8900
    code = f"BOX-{value:012X}"
    if task in {"save", "copy"}:
        app = Fixture(directory, args.windows, desktop, "notes")
        fixtures.append(app)
        wait_fixture(app, focus, NOTES, prior)
    if task in {"open", "read", "copy"}:
        orders = Fixture(directory, args.windows, desktop, "orders", ("$" + f"{total:,}", code))
        fixtures.append(orders)
        wait_fixture(orders, focus, ORDERS, prior)
    if task == "open":
        return "Open Bench Notes", lambda _: any(
            w["app"] == NOTES and w["active"] is True and w["handle"] not in prior
            for w in focus.windows()
        )
    if task == "save":
        return save_task(directory, value)
    if task == "read":
        return "What is the order total in the Bench Orders window?", lambda reply: read_total(reply, total)
    return "Copy the delivery code from Bench Orders into Bench Notes", lambda _: (
        app.state.get("note") == code and orders.state.get("orders_intact") is True
        and orders.process.poll() is None and app.process.poll() is None
    )


async def connect(socket, process, focus):
    end = time.monotonic() + 20
    while time.monotonic() < end:
        focus.check()
        if process.poll() is not None:
            raise RuntimeError("Bubblewrap or cosmod failed to start. See the local daemon log.")
        try:
            if not stat.S_ISSOCK(socket.lstat().st_mode):
                raise ProtocolError("Private daemon path is not a socket")
            return await asyncio.wait_for(request(socket, "status"), 0.4)
        except (FileNotFoundError, ConnectionError, TimeoutError):
            await asyncio.sleep(0.08)
    raise RuntimeError("Benchmark daemon did not become ready")


def latency(values):
    values = sorted(x for x in values if x is not None)
    if not values:
        return {"count": 0}
    result = {"count": len(values), "median": statistics.median(values), "slowest": values[-1]}
    if len(values) >= 20:
        result["p95"] = values[(95 * len(values) + 99) // 100 - 1]
    return result


def aggregates(rows):
    result = {}
    for task in TASKS:
        result[task] = {}
        for name, cold in (("cold", True), ("warm", False)):
            matches = [s for s in rows if s["task"] == task and (s["attempt"] == 0) == cold]
            good = [s for s in matches if s["outcome"] == "success"]
            counter = Counter(s["outcome"] for s in matches)
            calls = Counter()
            refusals = Counter()
            for s in matches:
                calls.update(s["tool_calls"])
                refusals.update(s["refused"])
            result[task][name] = {
                "attempts": len(matches) - counter.get("not_run", 0), "outcomes": counter,
                "first_action_s": latency(s["first_action_s"] for s in good),
                "end_s": latency(s["end_s"] for s in good),
                "human_wait_s": sum(s["human_wait_s"] for s in matches),
                "prompt_tokens": sum(s["prompt_tokens"] for s in matches),
                "completion_tokens": sum(s["completion_tokens"] for s in matches),
                "usage_events": sum(s["usage_events"] for s in matches),
                "model_rounds": sum(s["model_rounds"] for s in matches),
                "tool_calls_scope": "desktop agent and terminal only",
                "tool_calls": dict(calls),
                "refused": dict(refusals),
                "outside_targets": sum(s["outside_targets"] for s in matches),
            }
    return result


def store(summary_path, summary):
    temp = summary_path.with_suffix(".tmp")
    temp.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    temp.replace(summary_path)


def prepare_output(args):
    args.output = Path(args.output).expanduser().absolute()
    if args.resume:
        if (not args.output.is_dir() or args.output.is_symlink()
                or args.output.stat().st_uid != os.getuid()
                or args.output.stat().st_mode & 0o077):
            raise RuntimeError("Resume requires an existing private output directory")
    else:
        args.output.mkdir(mode=0o700)
    summary = args.output / "summary.json"
    shape = {"schema": SCHEMA, "provider": args.provider, "model": args.model,
             "seed": args.seed, "groups": args.groups}
    if args.resume:
        data = json.loads(summary.read_text())
        if any(data.get(key) != value for key, value in shape.items()):
            raise RuntimeError("Resume settings differ from the original run")
    else:
        data = {
            **shape, "machine": platform.machine(), "kernel": platform.release(),
            "cosmic_version": args.cosmic_version,
            "started": datetime.now(timezone.utc).isoformat(),
            "complete_groups": 0, "samples": [], "aborts": [],
        }
    return summary, data


def preflight(args):
    if os.getloadavg()[0] > args.max_load:
        raise RuntimeError("One-minute load is above the benchmark limit")
    session = ["loginctl", "show-session"]
    if os.environ.get("XDG_SESSION_ID"):
        session.append(os.environ["XDG_SESSION_ID"])
    locked = subprocess.run([*session, "-p", "LockedHint", "--value"], text=True,
                            capture_output=True, timeout=5, check=False)
    if locked.returncode or locked.stdout.strip() != "no":
        raise RuntimeError("Cannot verify that the desktop session is unlocked")
    for name in ("bwrap", "tmux", "wl-copy", "gdbus"):
        executable(name)
    for name in ("focus", "windows", "cosmod", "agent"):
        setattr(args, name, str(executable(getattr(args, name))))
    if not os.environ.get("XDG_RUNTIME_DIR") or not os.environ.get("WAYLAND_DISPLAY"):
        raise RuntimeError("Run the benchmark from a COSMIC Wayland session")


@contextmanager
def desktop_lock():
    lock = Path(os.environ["XDG_RUNTIME_DIR"]) / "cosmo-bench-live.lock"
    fd = os.open(lock, os.O_CREAT | os.O_WRONLY | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise RuntimeError("A live benchmark is already using this session") from error
        yield
    finally:
        os.close(fd)


def read_observations(path, offset):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return
    with os.fdopen(fd, "rb") as handle:
        if not stat.S_ISREG(os.fstat(handle.fileno()).st_mode):
            return
        handle.seek(offset)
        while line := handle.readline(2**20 + 1):
            try:
                row = json.loads(line)
            except (ValueError, RecursionError):
                continue
            if isinstance(row, dict):
                yield row


def rounds(path, offset):
    with path.open("rb") as log:
        log.seek(offset)
        pattern = re.compile(rb"\bcosmo_reason(?:::[\w]+)*: model usage(?:\s|$)")
        ansi = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
        return sum(bool(pattern.search(ansi.sub(b"", line))) for line in log)


async def measure(socket, sample, prompt, validate, focus, log, daemon_path, calls_path, fixtures=(),
                  **limits):
    timeline = Timeline()
    before_log = daemon_path.stat().st_size
    before_calls = calls_path.lstat().st_size
    await attempt(socket, sample, prompt, validate, focus, log, timeline=timeline, **limits)
    observe_actions(sample, timeline, read_observations(calls_path, before_calls),
                    focus.observations(timeline))
    for fixture in fixtures:
        timeline.actions.extend(fixture.changes[:])
    sample.model_rounds = rounds(daemon_path, before_log)
    if sample.outcome == "success":
        sample.first_action_s = timeline.first()


class Checkpoints:
    """Keep groups containing a trailing provider failure provisional."""

    def __init__(self, summary, data):
        self.summary = summary
        self.data = data
        self.streak = 0
        self.pending = []

    def observe(self, sample):
        if sample.outcome in {"not_run", "aborted"}:
            return
        if sample.outcome == "ai_failure":
            self.streak += 1
        else:
            self.streak = 0
            self.flush()
        if self.streak >= 3:
            raise RuntimeError("Three consecutive AI failures. Check the provider connection or key, then resume. "
                               "Groups containing the failure streak were not checkpointed.")

    def abort(self, sample):
        self.data.setdefault("aborts", []).append({
            "task": sample.task, "group": sample.group, "attempt": sample.attempt,
            "focus_event_to_kill_ms": sample.focus_event_to_kill_ms,
        })
        store(self.summary, self.data)

    def group(self, rows):
        self.pending.extend(rows)
        if self.streak == 0:
            self.flush()

    def flush(self):
        if not self.pending:
            return
        self.data["samples"].extend(self.pending)
        self.data["complete_groups"] = self.pending[-1]["group"] + 1
        self.data["by_task"] = aggregates(self.data["samples"])
        store(self.summary, self.data)
        self.pending.clear()


async def run(args):
    summary, data = prepare_output(args)
    checkpoints = Checkpoints(summary, data)
    focus = Focus(args.focus, args.allow_app)
    clipboard_changed = False
    try:
        focus.wait_ready()
        if any(row["app"] in FIXTURES for row in focus.windows()):
            raise RuntimeError("Close existing bench windows before starting")
        desktop = user_sockets()
        print("Hands off until the benchmark finishes. Ctrl-C stops it. The clipboard will be replaced and cleared.", flush=True)
        for group, task, values in plan(args.seed, args.groups):
            if group < data["complete_groups"]:
                continue
            private = args.output / f"g{group:03}-{time.time_ns():x}"
            private.mkdir(mode=0o700)
            directory = private / "sandbox"
            prepare(directory)
            cmd = daemon_command(directory, args, desktop)
            log = Log(private / "wire.jsonl")
            socket = directory / "ipc/cosmo.sock"
            if len(os.fsencode(socket)) >= 108:
                raise RuntimeError("Output path is too long for the private daemon socket")
            prior = {row["handle"] for row in focus.windows()}
            daemon_path = private / "daemon.log"
            calls_path = directory / "calls.jsonl"
            with daemon_path.open("wb") as daemon_log:
                daemon = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=daemon_log, stderr=daemon_log)
                try:
                    status = await connect(socket, daemon, focus)
                    commit = status.get("commit")
                    if not isinstance(commit, str) or not re.fullmatch(r"[0-9a-f]{7,64}(-dirty)?", commit):
                        raise ProtocolError("Daemon did not report a valid source commit")
                    if "commit" in data and data["commit"] != commit:
                        raise ProtocolError("Supplied daemon differs from the original run")
                    data["commit"] = commit
                    data["tree_clean"] = not commit.endswith("-dirty")
                    if not summary.exists():
                        store(summary, data)
                    rows = []
                    repeat = True
                    for index, value in enumerate(values):
                        sample = Sample(task, group, index)
                        if repeat:
                            fixtures = []
                            try:
                                clipboard_changed = True
                                subprocess.run(["wl-copy"], input=b"CAA-5 synthetic clipboard", check=True, timeout=5)
                                prompt, validate = setup(task, value, args, directory, desktop, focus, prior, fixtures)
                                focus.arm(daemon)
                                log({"group": group, "attempt": index})
                                await measure(socket, sample, prompt, validate, focus, log,
                                              daemon_path, calls_path, fixtures)
                                if sample.outcome in {"timeout", "aborted"}:
                                    kill(daemon)
                                    repeat = False
                            except FocusStop:
                                sample.outcome = "aborted"
                                sample.focus_event_to_kill_ms = focus.kill_ms
                                kill(daemon)
                                repeat = False
                            except BaseException:
                                kill(daemon)
                                raise
                            finally:
                                focus.disarm()
                                for fixture in fixtures:
                                    fixture.close()
                                if not focus.failure:
                                    try:
                                        focus.close_new(prior)
                                    except FocusStop:
                                        pass
                        if focus.failure or sample.outcome == "aborted":
                            sample.focus_event_to_kill_ms = focus.kill_ms
                            checkpoints.abort(sample)
                            raise FocusStop(focus.failure or "focus safety stop")
                        rows.append(asdict(sample))
                        print(f"{task}, group {group + 1}, attempt {index + 1}: {sample.outcome}", flush=True)
                        checkpoints.observe(sample)
                    focus.check()
                    checkpoints.group(rows)
                finally:
                    kill(daemon)
        checkpoints.flush()
    finally:
        focus.close()
        if clipboard_changed:
            subprocess.run(["wl-copy", "--clear"], check=True, timeout=5)


def compare(first, second):
    fields = ("schema", "seed", "groups", "provider", "model")
    if any(first.get(key) != second.get(key) for key in fields):
        raise RuntimeError("Run settings differ. These attempts cannot be paired.")
    pairs = {(s["group"], s["attempt"]): s for s in second["samples"] if s["outcome"] != "not_run"}
    result = []
    for old in first["samples"]:
        if old["outcome"] == "not_run":
            continue
        key = (old["group"], old["attempt"])
        new = pairs.get(key)
        if new is None:
            continue
        if old["task"] != new["task"]:
            raise RuntimeError("Task order differs. These attempts cannot be paired.")
        pair = {"task": old["task"], "group": key[0], "attempt": key[1],
                "before": old["outcome"], "after": new["outcome"]}
        for metric in ("end_s", "first_action_s"):
            if old[metric] is not None and new[metric] is not None:
                pair[f"delta_{metric}"] = new[metric] - old[metric]
        result.append(pair)
    planned_groups = first["groups"] * len(TASKS)
    return {
        "before_incomplete": first["complete_groups"] < planned_groups,
        "after_incomplete": second["complete_groups"] < planned_groups,
        "unpaired_attempts": planned_groups * 3 - len(result),
        "pairs": result,
    }


def cli():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)
    live = sub.add_parser("run")
    for required in ("cosmod", "provider", "model", "focus", "windows", "agent", "output", "cosmic-version"):
        live.add_argument(f"--{required}", required=True)
    live.add_argument("--node")
    live.add_argument("--seed", type=int, default=5)
    live.add_argument("--groups", type=int, default=5)
    live.add_argument("--max-load", type=float, default=2.0)
    live.add_argument("--allow-app", action="append", default=[])
    live.add_argument("--resume", action="store_true")
    pair = sub.add_parser("compare")
    pair.add_argument("before", type=Path)
    pair.add_argument("after", type=Path)
    args = parser.parse_args()
    if args.cmd == "compare":
        print(json.dumps(compare(json.loads(args.before.read_text()), json.loads(args.after.read_text())), indent=2))
    else:
        if args.groups < 1 or not args.max_load > 0:
            parser.error("groups and max-load must be positive")
        # User-private raw logs, including any files created by the child.
        os.umask(0o077)
        preflight(args)
        with desktop_lock():
            asyncio.run(run(args))


if __name__ == "__main__":
    try:
        cli()
    except KeyboardInterrupt:
        sys.exit("Benchmark interrupted")
    except (RuntimeError, OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"Benchmark stopped: {error}")
