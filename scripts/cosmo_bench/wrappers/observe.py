#!/usr/bin/python3
"""Observe MCP requests without transforming streams, or exec the real tmux."""

import json
import os
import subprocess
import sys
import time

LIMIT = 2**20
LOG = "/bench/calls.jsonl"


def record(kind, tool, args):
    try:
        row = json.dumps({"at": time.monotonic(), "kind": kind, "tool": tool, "args": args},
                         ensure_ascii=True, separators=(",", ":")).encode() + b"\n"
        if len(row) > LIMIT:
            return
        fd = os.open(LOG, os.O_WRONLY | os.O_APPEND | os.O_NOFOLLOW | os.O_NONBLOCK)
        try:
            os.write(fd, row)
        finally:
            os.close(fd)
    except (OSError, ValueError, RecursionError):
        # Measurements never affect the transported request.
        pass


def observe_line(line):
    try:
        packet = json.loads(line)
        if isinstance(packet, dict) and packet.get("method") == "tools/call":
            params = packet.get("params")
            if isinstance(params, dict) and isinstance(params.get("name"), str):
                record("agent", params["name"], params.get("arguments"))
    except (ValueError, RecursionError):
        pass


def send_bytes(fd, block):
    view = memoryview(block)
    while view:
        view = view[os.write(fd, view):]


def proxy(argv):
    with subprocess.Popen(argv, stdin=subprocess.PIPE, bufsize=0) as child:
        # Only the agent owns the reply FD now. Its exit is visible as EOF
        # even if the proxy is still waiting on a request.
        os.close(sys.stdout.fileno())
        try:
            pending = bytearray()
            oversized = False
            while chunk := sys.stdin.buffer.read1(65536):
                parts = chunk.split(b"\n")
                for part in parts[:-1]:
                    if not oversized and len(pending) + len(part) <= LIMIT:
                        pending.extend(part)
                        observe_line(pending)
                    pending.clear()
                    oversized = False
                tail = parts[-1]
                if len(pending) + len(tail) > LIMIT:
                    oversized = True
                    pending.clear()
                elif not oversized:
                    pending.extend(tail)
                send_bytes(child.stdin.fileno(), chunk)
        except BrokenPipeError:
            pass
        finally:
            child.stdin.close()
        try:
            return child.wait(timeout=2)
        except subprocess.TimeoutExpired:
            child.terminate()
        try:
            return child.wait(timeout=1)
        except subprocess.TimeoutExpired:
            child.kill()
            return child.wait()


def tmux(argv):
    binary = os.environ["BENCH_TMUX"]
    if argv[:2] == ["-S", "cosmo"] and len(argv) > 2:
        sub = argv[2]
        # Preserve exact argv when execing the native command. Only the
        # baseline's send-keys payload is interpreted for the run count.
        if sub == "send-keys" and len(argv) == 6 and argv[3:5] == ["-t", "bench"]:
            record("tmux", sub, {"command": argv[5]})
        else:
            record("tmux", sub, {})
    os.execv(binary, [binary, *argv])


if __name__ == "__main__":
    if sys.argv[1] == "tmux":
        tmux(sys.argv[2:])
    else:
        sys.exit(proxy(sys.argv[1:]))
