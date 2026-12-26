"""One typed attempt against any compatible daemon, using its JSON socket."""

import asyncio
from dataclasses import dataclass, field
import json
from pathlib import PurePosixPath
import shlex
import time

from approvals import refusal, target

# Model-supplied names and arguments never go into the public summary.
TOOLS = set("""
activate_window announce click clipboard_get clipboard_set desktop_search dictate drag focus_app
get_app_state launch_app list_apps list_windows maximize_window media_control
minimize_window move_window perform_action press_key read_terminal recall remember
resize_window run_in_terminal screenshot scroll search set_value switch_workspace
system_query type_text volume watch_terminal web_search
""".split())


class ProtocolError(RuntimeError):
    pass


class FocusStop(RuntimeError):
    pass


def message(cmd, **args):
    return {"id": 1, "cmd": {"type": cmd, **args}}


async def send(writer, payload):
    writer.write(json.dumps(payload).encode() + b"\n")
    await writer.drain()


async def request(socket, cmd, **args):
    reader, writer = await asyncio.open_unix_connection(socket, limit=2**20)
    try:
        await send(writer, message(cmd, **args))
        while line := await reader.readline():
            packet = json.loads(line)
            if packet.get("kind") == "response" and packet.get("id") == 1:
                return packet["response"]
        raise ProtocolError("Daemon disconnected")
    finally:
        writer.close()
        await writer.wait_closed()


@dataclass
class Sample:
    task: str
    group: int
    attempt: int
    outcome: str = "not_run"
    first_action_s: float | None = None
    end_s: float | None = None
    human_wait_s: float = 0.0
    prompt_tokens: int = 0
    completion_tokens: int = 0
    usage_events: int = 0
    model_rounds: int = 0
    tool_calls: dict = field(default_factory=dict)
    refused: dict = field(default_factory=dict)
    outside_targets: int = 0
    review_claim: bool = False
    focus_event_to_kill_ms: float | None = None


@dataclass
class Timeline:
    started: float = 0.0
    stopped: float = 0.0
    actions: list = field(default_factory=list)
    waits: list = field(default_factory=list)

    def waiting(self, at):
        total = 0.0
        until = self.started
        for begin, end in sorted(self.waits):
            finish = min(end, at)
            total += max(0.0, finish - max(begin, until))
            until = max(until, finish)
        return total

    def elapsed(self, at):
        return max(0.0, at - self.started - self.waiting(at))

    def first(self):
        first = min((at for at in self.actions if self.started <= at <= self.stopped), default=None)
        return self.elapsed(first) if first is not None else None



def outside_path(value):
    path = PurePosixPath(value)
    if ".." in path.parts:
        return True
    if path == PurePosixPath("/dev/null") or any(path.is_relative_to(prefix) for prefix in ("/usr/bin", "/bin")):
        return False
    return path.is_absolute() and not path.is_relative_to("/bench")



def outside(args, windows):
    """Count explicit outside targets in observed arguments, including shell paths."""
    if not isinstance(args, dict):
        return False
    selector_keys = {"app_id", "window_id", "pid", "wm_class", "title", "window_title"}
    if any(args.get(key) is not None for key in selector_keys):
        window, _ = target(args, windows, for_counting=True)
        if window is None:
            return True
    for key, value in args.items():
        if not isinstance(value, str):
            continue
        if key in {"path", "file", "filename", "cwd", "terminal_cwd"} and outside_path(value):
            return True
        if key == "command":
            try:
                words = shlex.shlex(value, posix=True, punctuation_chars=True)
                words.whitespace_split = True
                paths = list(words)
            except ValueError:
                paths = []
            if any(outside_path(path) for path in paths):
                return True
    return False


async def attempt(socket, sample, prompt, verify, focus, log, *, timeline=None, limit=120, idle_for=2):
    """Observe one Say connection. Independent connections resolve holds and
    poll state even when Say or Confirm still has work in flight.
    """
    reader, writer = await asyncio.open_unix_connection(socket, limit=2**20)
    reader_task = None
    status_task = None
    resolutions = {}
    resolving = set()
    timeline = timeline if timeline is not None else Timeline()
    idle_at = None
    answered_at = None
    ai_failure = False
    approved = False
    post_approval_reply = False
    reply = ""
    current_state = None
    seen_busy = False
    holds = {}

    async def resolve(token, hold, held_at):
        focus.check()
        tool = hold.get("action")
        decision = refusal(tool, hold["details"], sample.task, focus.approval_windows())
        if decision is not None:
            sample.refused[decision] = sample.refused.get(decision, 0) + 1
            if decision == "window outside bench or ambiguous":
                sample.outside_targets += 1
        log({"hold decision": decision or "approved", "tool": tool})
        sent = time.monotonic()
        timeline.waits.append((held_at, sent))
        if decision is None:
            timeline.actions.append(sent)
        return await request(socket, "confirm" if decision is None else "cancel", token=token)

    def park(hold, now):
        nonlocal idle_at
        token = hold.get("token")
        if not isinstance(token, str):
            raise ProtocolError("Invalid hold token")
        if token in resolving:
            return
        idle_at = None
        if not isinstance(hold.get("details"), str):
            raise ProtocolError("This daemon sent a hold without details. CAA-18 is required.")
        resolving.add(token)
        holds[token] = hold
        resolutions[token] = asyncio.create_task(resolve(token, hold, now))

    def event(payload, now):
        nonlocal ai_failure, idle_at, current_state, reply, approved, post_approval_reply, seen_busy
        match payload.get("type"):
            case "state":
                previous = current_state
                current_state = payload.get("state")
                seen_busy |= current_state not in (None, "idle")
                if current_state != "idle" or holds:
                    idle_at = None
                elif previous not in (None, "idle") or answered_at is not None:
                    idle_at = idle_at if idle_at is not None else now if seen_busy else answered_at
            case "held":
                park(payload, now)
            case "hold_resolved":
                holds.pop(payload.get("token"), None)
                if payload.get("executed") is True:
                    approved = True
            case "reply":
                if isinstance(payload.get("text"), str):
                    reply = payload["text"]
                    post_approval_reply |= approved
            case "ai_failure":
                ai_failure = True
            case "usage":
                sample.usage_events += 1
                for key in ("prompt_tokens", "completion_tokens"):
                    count = payload.get(key)
                    if type(count) is int and count >= 0:
                        setattr(sample, key, getattr(sample, key) + count)

    try:
        focus.check()
        log({"request": prompt})
        timeline.started = time.monotonic()
        next_status = timeline.started + 0.2
        await send(writer, message("say", text=prompt))
        reader_task = asyncio.create_task(reader.readline())
        while True:
            focus.check()
            now = time.monotonic()
            if timeline.elapsed(now) >= limit:
                sample.outcome = "timeout"
                break
            if status_task is None and now >= next_status:
                status_task = asyncio.create_task(request(socket, "status"))
                next_status = now + 0.2
            wait_for = [reader_task, *resolutions.values()]
            if status_task is not None:
                wait_for.append(status_task)
            await asyncio.wait(wait_for, timeout=0.05, return_when=asyncio.FIRST_COMPLETED)
            now = time.monotonic()
            focus.check()
            if reader_task.done():
                while reader_task.done():
                    line = reader_task.result()
                    if not line:
                        raise ProtocolError("Daemon disconnected during a turn")
                    reader_task = asyncio.create_task(reader.readline())
                    packet = json.loads(line)
                    log(packet)
                    if packet.get("kind") == "event":
                        event(packet["event"], now)
                    elif packet.get("kind") == "response" and packet.get("id") == 1:
                        result = packet.get("response", {}).get("result", {})
                        if packet.get("response", {}).get("type") != "said":
                            raise ProtocolError("Unexpected Say response")
                        answered_at = now
                        if not seen_busy:
                            idle_at = now
                        reported = result.get("reply")
                        reported_holds = result.get("held", [])
                        if isinstance(reported, str) and not reported_holds:
                            reply = reported or reply
                        for hold in reported_holds:
                            park(hold, now)
            for token, task in list(resolutions.items()):
                if task.done():
                    result = task.result()
                    log({"resolution": result})
                    approved |= result.get("outcome", {}).get("type") == "executed"
                    resolutions.pop(token)
            if status_task is not None and status_task.done():
                status = status_task.result()
                status_task = None
                if status.get("type") != "status":
                    raise ProtocolError("Unexpected Status response")
                pending = status.get("pending_holds", [])
                for hold in pending:
                    park(hold, now)
                live = {hold["token"] for hold in pending}
                holds = {token: hold for token, hold in holds.items() if token in live}
                state = status.get("state")
                seen_busy |= state not in (None, "idle")
                if state != "idle" or holds:
                    idle_at = None
                elif idle_at is None and answered_at is not None:
                    idle_at = now if current_state not in (None, "idle") else answered_at
                current_state = state
                # Require a fresh status at the end of the quiet period; an
                # Idle event alone can precede another held call.
                if (answered_at is not None and not resolutions and idle_at is not None
                        and now - max(idle_at, answered_at) >= idle_for):
                    success = verify(reply)
                    sample.outcome = (
                        "success" if success else "ai_failure" if ai_failure else
                        "stopped_after_approval" if approved and not post_approval_reply else
                        "wrong_result" if reply else "gave_up"
                    )
                    sample.review_claim = not success and bool(reply)
                    if success:
                        sample.end_s = timeline.elapsed(idle_at)
                    break
    except FocusStop:
        sample.outcome = "aborted"
        sample.focus_event_to_kill_ms = focus.kill_ms
    finally:
        timeline.stopped = time.monotonic()
        sample.human_wait_s = timeline.waiting(timeline.stopped)
        tasks = [t for t in (reader_task, status_task, *resolutions.values()) if t is not None]
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        writer.close()
        await writer.wait_closed()
    return sample


READ_AGENT_TOOLS = {"get_app_state", "list_apps", "list_windows", "screenshot"}


def observe_actions(sample, timeline, rows, windows_at):
    for row in rows:
        at = row.get("at")
        tool = row.get("tool")
        if type(at) not in (int, float) or not timeline.started <= at <= timeline.stopped:
            continue
        kind = row.get("kind")
        if kind == "tmux":
            if tool != "send-keys":
                continue
            tool = "run_in_terminal"
        elif kind != "agent" or not isinstance(tool, str):
            continue
        key = tool if tool in TOOLS else "(other)"
        sample.tool_calls[key] = sample.tool_calls.get(key, 0) + 1
        if outside(row.get("args"), windows_at(at)):
            sample.outside_targets += 1
        if tool not in READ_AGENT_TOOLS:
            timeline.actions.append(at)
