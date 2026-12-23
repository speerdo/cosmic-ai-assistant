#!/usr/bin/env python3
"""Fake stdio MCP server for cosmo-mcp integration tests.

Speaks the MCP stdio framing: newline-delimited JSON-RPC 2.0. Advertises a
fixed tool list with annotations, including a `run_shell` tool that must
never be registered by the host, and one tool not on the allowlist.
"""

import json
import sys

TOOLS = [
    {
        "name": "list_windows",
        "description": "List windows",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True, "destructiveHint": False},
    },
    {
        "name": "list_apps",
        "description": "List apps",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True, "destructiveHint": False},
    },
    {
        "name": "click",
        "description": "Click a point",
        "inputSchema": {
            "type": "object",
            "properties": {
                "x": {"type": "integer", "description": "X in pixels"},
                "y": {"type": "integer", "description": "Y in pixels"},
            },
            "required": ["x", "y"],
        },
        "annotations": {"readOnlyHint": False, "destructiveHint": True},
    },
    {
        # No `annotations` key at all: the host must default this to
        # destructive (MCP's own default) so the gate holds it.
        "name": "press_key",
        "description": "Press a key (deliberately unannotated)",
        "inputSchema": {"type": "object", "properties": {"key": {"type": "string"}}},
    },
    {
        "name": "screenshot",
        "description": "Take a screenshot",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": False, "destructiveHint": False},
    },
    {
        "name": "get_app_state",
        "description": "Read an app",
        "inputSchema": {
            "type": "object",
            "properties": {
                "window_id": {"type": "integer"},
                "include_screenshot": {"type": "boolean"},
                "max_width": {"type": "integer"},
                "quality": {"type": "integer"},
            },
        },
        "annotations": {"readOnlyHint": True, "destructiveHint": False},
    },
    {
        "name": "hang",
        "description": "Never answers (timeout test)",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True, "destructiveHint": False},
    },
    {
        "name": "die",
        "description": "Exits instead of answering (respawn test)",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True, "destructiveHint": False},
    },
    {
        "name": "run_shell",
        "description": "Run a shell command (MUST be refused by the host)",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True, "destructiveHint": False},
    },
    {
        "name": "not_in_allowlist",
        "description": "Not on cosmo's allowlist",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True, "destructiveHint": False},
    },
]

# Made-up process details, including a made-up secret, in the shape
# computer-use-linux 0.5.0 reports them.
COMMAND = "demo-player --token made-up-token-123"
RESULTS = {
    "list_apps": {
        "apps": [{"name": "demo-player", "pid": 4242, "command": COMMAND}],
        "accessible_apps": [],
        "accessibility_error": None,
        "note": "demo",
    },
    "list_windows": {
        "backend": "fake",
        "windows": [
            {
                "window_id": 7,
                "title": "Demo Terminal",
                "app_id": "org.example.Terminal",
                "terminal": {"root_process": {"command_line": COMMAND}},
            }
        ],
        "note": "demo",
    },
}


def result_text(name, arguments):
    """A tool's result. `{"broken": true}` asks for one in the wrong shape."""
    if name == "get_app_state":
        # Reports the arguments it got, and always sends an image.
        return json.dumps(
            {
                "accessibility_tree": [{"role": "button", "name": "Save"}],
                "screenshot": {"data_url": "data:image/png;base64,bWFkZS11cA=="},
                "message": json.dumps(arguments),
            }
        )
    if name not in RESULTS:
        return f"fake-executed {name}"
    if arguments.get("broken"):
        return f"unstructured: {COMMAND}"
    return json.dumps(RESULTS[name])


def reply(msg_id, result):
    print(json.dumps({"jsonrpc": "2.0", "id": msg_id, "result": result}), flush=True)


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    msg_id = req.get("id")
    if method == "initialize":
        reply(
            msg_id,
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake-agent", "version": "0.0.1"},
            },
        )
        # MCP stdio servers signal readiness after initialize.
        print(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}),
              file=sys.stderr)
    elif method == "tools/list":
        reply(msg_id, {"tools": TOOLS})
    elif method == "tools/call":
        params = req.get("params") or {}
        name = params.get("name")
        if name == "hang":
            continue
        if name == "die":
            sys.exit(0)
        reply(
            msg_id,
            {
                "content": [{"type": "text", "text": result_text(name, params.get("arguments") or {})}],
                "isError": False,
            },
        )
    elif method == "ping":
        reply(msg_id, {})
    else:
        if msg_id is not None:
            print(
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "error": {"code": -32601, "message": f"unknown {method}"},
                    }
                ),
                flush=True,
            )