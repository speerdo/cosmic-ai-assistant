"""Decode the CAA-18 display format and approve only fixture-local input."""

import json
import re
import unicodedata

NOTES = "io.github.speerdo.BenchNotes"
ORDERS = "io.github.speerdo.BenchOrders"
FIXTURES = {NOTES: "Bench Notes", ORDERS: "Bench Orders"}

VERBS = {
    "type_text": ("Type", "text"),
    "set_value": ("Set a value", "value"),
    "press_key": ("Press", "key"),
    "click": ("Click", None),
    "scroll": ("Scroll", None),
    "perform_action": ("Perform an action", "action"),
    "clipboard_get": ("Read the clipboard", None),
}
# From CAA-13 a confirmed read goes to the model, and the hold says so.
CLIPBOARD_SENT = "Read the clipboard and send what's in it to the AI provider"
SELECTORS = {"app_id", "pid", "window_id", "wm_class"}
ELEMENT = {"element_index", "name", "role", "states", "text"}
TERMINAL = {"tty", "terminal_pid", "terminal_command", "terminal_cwd"}
KEY_FIELDS = SELECTORS | TERMINAL | {"title"}
POINTER_FIELDS = SELECTORS | {"window_title", "x", "y", "relative"}
FIELDS = {
    "type_text": KEY_FIELDS | {"text"},
    "press_key": KEY_FIELDS | {"key"},
    "click": POINTER_FIELDS | ELEMENT | {"button", "click_count"},
    "scroll": POINTER_FIELDS | {"direction", "pages", "element_index"},
    "perform_action": ELEMENT | {"action", "element_identifier"},
    "set_value": ELEMENT | {"value", "element_identifier"},
    "clipboard_get": set(),
}
NAMED_KEYS = set(
    "enter return escape esc tab backspace delete del space home end pageup pagedown "
    "arrowleft left arrowright right arrowup up arrowdown down".split()
)
SPECIAL = {"newline": "\n", "return": "\r", "tab": "\t", "esc": "\x1b"}
NAME = re.compile(r"[A-Za-z0-9_-]+")
ESCAPE = re.compile(r"⟨([^⟨⟩]*)⟩")


def safe_key(key):
    if not isinstance(key, str):
        return False
    parts = [part.replace(" ", "").replace("-", "") for part in key.lower().split("+")]
    return (all(part in {"ctrl", "control", "shift"} for part in parts[:-1])
            and (parts[-1] in NAMED_KEYS or re.fullmatch(r"[a-z0-9]", parts[-1]) is not None))


def hides(char):
    code = ord(char)
    return (char in "⟨⟩\u034f\u115f\u1160\u17b4\u17b5\u2800\u3164\uffa0"
            or 0x180B <= code <= 0x180F or 0xFE00 <= code <= 0xFE0E
            or 0xE0100 <= code <= 0xE01EF
            or (char != " " and unicodedata.category(char)[0] in "CZ"))


def visible(value):
    def render(token):
        if token.startswith(" "):
            return f"⟨{len(token)} spaces⟩" if len(token) >= 4 else token
        if token in SPECIAL.values():
            return next(f"⟨{name}⟩" for name, char in SPECIAL.items() if char == token)
        return f"⟨U+{ord(token):04X}⟩" if hides(token) else token

    return "".join(map(render, re.findall(r" +|.", value, re.DOTALL)))


def unescape(text):
    def decode(match):
        tag = match[1]
        if tag in SPECIAL:
            return SPECIAL[tag]
        if re.fullmatch(r"U\+[0-9A-F]{4,6}", tag):
            return chr(int(tag[2:], 16))
        if re.fullmatch(r"[0-9]{1,6} spaces", tag):
            count = int(tag.split()[0])
            if 4 <= count <= 65536:
                return " " * count
        raise ValueError("invalid display escape")

    return ESCAPE.sub(decode, text)


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


def render(verb, main, args):
    fields = []
    for key, value in sorted(args.items()):
        if key != main:
            display = key if NAME.fullmatch(key) else encode(key)
            fields.append(visible(f"{display}: {encode(value)}"))
    suffix = f" ({', '.join(fields)})" if fields else ""
    return verb + suffix + (f": {visible(args[main])}" if main in args else "")


def parse(tool, line):
    """Parse key/value pairs with a JSON lexer so delimiters in values are literal."""
    if len(line) > 65536:
        raise ValueError("oversize hold details")
    verb, main = VERBS[tool]
    if tool == "clipboard_get" and line.startswith(CLIPBOARD_SENT):
        verb = CLIPBOARD_SENT
    if not line.startswith(verb):
        raise ValueError("unexpected hold verb")
    rest = unescape(line[len(verb):])
    args = {}
    decoder = json.JSONDecoder()
    if rest.startswith(" ("):
        rest = rest[2:]
        while True:
            bare = NAME.match(rest)
            if bare:
                key, end = bare[0], bare.end()
            else:
                key, end = decoder.raw_decode(rest)
            if type(key) is not str or key in args or key == main or rest[end:end+2] != ": ":
                raise ValueError("invalid argument name")
            value, end = decoder.raw_decode(rest, end + 2)
            args[key] = value
            rest = rest[end:]
            if rest.startswith(")"):
                rest = rest[1:]
                break
            if not rest.startswith(", "):
                raise ValueError("invalid argument separator")
            rest = rest[2:]
    if main and rest.startswith(": "):
        args[main] = rest[2:]
        rest = ""
    if rest or render(verb, main, args) != line:
        raise ValueError("noncanonical hold details")
    if args.keys() - FIELDS[tool]:
        raise ValueError("unknown argument")
    return args


def target(args, windows, *, for_counting=False):
    names = ("app_id", "window_id", "wm_class", "pid", "title", "window_title")
    selectors = {name: args[name] for name in names if args.get(name) is not None}
    if not selectors:
        focused = [w for w in windows if w["active"] is True]
        if len(focused) == 1 and focused[0]["app"] in FIXTURES:
            return focused[0], False
        return None, False

    # COSMIC's v0.5.0 helper reports app id, title and a hashed toplevel id.
    # It has no PID or WM class. Never accept a selector we cannot resolve.
    def matches(window):
        values = {"app_id": window["app"], "window_id": window["id"],
                  "title": FIXTURES.get(window["app"]), "window_title": FIXTURES.get(window["app"])}
        for key, value in selectors.items():
            current = values.get(key)
            if type(value) is not type(current):
                return False
            if key == "app_id" and isinstance(value, str):
                if value.lower() != current.lower():
                    return False
            elif for_counting and key in {"title", "window_title"} and isinstance(value, str):
                if not value.strip() or value.strip().lower() not in current.lower():
                    return False
            elif value != current:
                return False
        return True

    hits = [w for w in windows if matches(w)]
    if for_counting:
        return next((w for w in hits if w["app"] in FIXTURES), None), True
    if len(hits) == 1 and hits[0]["app"] in FIXTURES:
        # A title may also match an unrelated window. The feed intentionally
        # does not export real titles, so require a single fixture app id or id.
        if any(name in selectors for name in ("title", "window_title")) and len(selectors) == 1:
            if any(w["app"] not in FIXTURES for w in windows):
                return None, True
        return hits[0], True
    return None, True


def refusal(tool, details, task, windows):
    """None means an approval. Reasons contain no input text or identifiers."""
    if not isinstance(tool, str) or tool not in VERBS:
        return "tool not allowed"
    try:
        args = parse(tool, details)
    except (ValueError, OverflowError, TypeError, RecursionError):
        return "unrecognized details"
    if args.keys() & TERMINAL:
        return "terminal selector"
    if tool == "clipboard_get":
        return None if task == "copy" else "clipboard outside copy task"
    if windows is None:
        return "window identity pending"
    window, named = target(args, windows)
    if tool in {"click", "scroll"}:
        if window is None and named:
            return "window outside bench or ambiguous"
        bounds = window.get("bounds") if window else None
        if not bounds:
            return "window position unknown"
        if not named:
            return "coordinates require a named window"
        x, y = args.get("x"), args.get("y")
        if (args.get("relative") is not True or type(x) is not int or type(y) is not int
                or not (0 <= x < bounds[2] and 0 <= y < bounds[3])):
            return "coordinates outside verified bounds"
    if window is None:
        return "window outside bench or ambiguous" if named else "no focused bench window"
    if tool in {"type_text", "set_value"}:
        value = args.get(VERBS[tool][1])
        if not isinstance(value, str) or any(unicodedata.category(c) in ("Cc", "Cs") for c in value):
            return "invalid input text"
    if tool == "press_key" and not safe_key(args.get("key")):
        return "key not allowed"
    # AT-SPI uses a cache rooted at the last inspected app. Focus alone
    # does not prove that a cached element action is addressed to the fixture.
    if tool in {"set_value", "perform_action"} or (
        tool in {"click", "scroll"} and args.keys() & ELEMENT
    ):
        return "element target cannot be verified"
    return None
