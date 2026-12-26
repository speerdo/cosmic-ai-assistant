"""Build a disposable mount and PID namespace for one daemon group."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile

ROOT = Path("/bench")
SYSTEM_TREES = ("/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc")
WRAPPERS = Path(__file__).resolve().with_name("wrappers")
RUNTIME = Path("/run/user") / str(os.getuid())


def executable(path):
    found = shutil.which(str(path))
    if not found:
        raise RuntimeError(f"Required executable missing: {Path(path).name}")
    return Path(found).resolve(strict=True)


def is_socket(path):
    try:
        return stat.S_ISSOCK(Path(path).stat().st_mode)
    except FileNotFoundError:
        return False


def user_sockets():
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    wayland = runtime / os.environ["WAYLAND_DISPLAY"]
    if not is_socket(wayland):
        raise RuntimeError("The COSMIC Wayland socket is unavailable")
    bus = os.environ.get("DBUS_SESSION_BUS_ADDRESS", f"unix:path={runtime / 'bus'}")
    if not bus.startswith("unix:path=") or ";" in bus:
        raise RuntimeError("The benchmark requires a pathname session bus")
    session = Path(bus.removeprefix("unix:path=").split(",", 1)[0])
    if not is_socket(session):
        raise RuntimeError("The session bus socket is unavailable")

    sockets = {RUNTIME / "wayland-0": wayland, RUNTIME / "bus": session}
    ydotool = Path(os.environ.get("YDOTOOL_SOCKET", runtime / ".ydotool_socket"))
    if is_socket(ydotool):
        sockets[RUNTIME / ".ydotool_socket"] = ydotool
    # The AT-SPI bus may use an abstract address (no mount needed) or a
    # pathname. Get only its address, never session bus credentials.
    query = subprocess.run(
        ["gdbus", "call", "--session", "--dest", "org.a11y.Bus",
         "--object-path", "/org/a11y/bus", "--method", "org.a11y.Bus.GetAddress"],
        capture_output=True, text=True, timeout=5, check=False,
    )
    address = query.stdout.split("'")[1] if "'" in query.stdout else ""
    env = {
        "WAYLAND_DISPLAY": str(RUNTIME / "wayland-0"),
        "DBUS_SESSION_BUS_ADDRESS": f"unix:path={RUNTIME / 'bus'}",
        "YDOTOOL_SOCKET": str(RUNTIME / ".ydotool_socket"),
        "QT_QPA_PLATFORM": "wayland",
        "XDG_SESSION_TYPE": "wayland",
        "XDG_CURRENT_DESKTOP": "COSMIC",
    }
    if address.startswith("unix:path="):
        socket = Path(address.removeprefix("unix:path=").split(",", 1)[0])
        if is_socket(socket):
            sockets[RUNTIME / "at-spi-bus"] = socket
            env["AT_SPI_BUS_ADDRESS"] = f"unix:path={RUNTIME / 'at-spi-bus'}"
    elif address.startswith("unix:abstract="):
        env["AT_SPI_BUS_ADDRESS"] = address
    system = Path("/run/dbus/system_bus_socket")
    if is_socket(system):
        sockets[system] = system
    return sockets, env


def resolver_mount():
    """Expose the resolver file when its symlink leaves a mounted system tree."""
    config = Path("/etc/resolv.conf")
    source = config.resolve(strict=True)
    target = config
    while any(target.is_relative_to(tree) for tree in SYSTEM_TREES):
        if not target.is_symlink():
            return []
        target = Path(os.path.normpath(target.parent / target.readlink()))
    return ["--ro-bind", str(source), str(target)]



def command(directory, inner, mounts=None, sockets=None, display=None, runtime=None):
    directory = Path(directory).resolve(strict=True)
    # Mount system directories individually. This also hides alternate
    # homes, /var/home and other user data outside /home.
    argv = [str(executable("bwrap")), "--unshare-pid", "--unshare-ipc",
            "--die-with-parent", "--new-session", "--clearenv", "--proc", "/proc",
            "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs", "/run",
            "--tmpfs", "/dev/shm", "--dir", "/home", "--dir", "/var",
            "--dir", str(RUNTIME), "--bind", str(directory), str(ROOT)]
    for path in SYSTEM_TREES:
        if Path(path).exists():
            argv += ["--ro-bind", path, path]
    # GUI libraries need render devices. Input is routed through the
    # authorized desktop sockets or the specific uinput device.
    for path in ("/dev/dri", "/dev/uinput"):
        if Path(path).exists():
            argv += ["--dev-bind", path, path]
    for target, src in (mounts or {}).items():
        argv += ["--ro-bind", str(src), str(target)]
    runtime = runtime or directory / "ipc"
    if (runtime / "cosmo.sock").exists():
        raise RuntimeError("A private benchmark socket already exists")
    # Keep the daemon socket in the bench tree, and mount just the host
    # sockets this process needs over entries in its private runtime.
    argv += ["--bind", str(runtime), str(RUNTIME)]
    for target, source in (sockets or {}).items():
        argv += ["--ro-bind", str(source), str(target)]
    argv += resolver_mount()
    env = {
        "HOME": "/bench/home", "XDG_CONFIG_HOME": "/bench/config",
        "XDG_STATE_HOME": "/bench/state", "XDG_DATA_HOME": "/bench/data",
        "XDG_DATA_DIRS": "/bench/data", "XDG_CACHE_HOME": "/bench/cache",
        "XDG_RUNTIME_DIR": str(RUNTIME), "PATH": "/bench-node:/usr/bin:/bin",
        "SHELL": "/bin/bash", "NO_COLOR": "1", "LANG": "C.UTF-8", **(display or {}),
    }
    if os.environ.get("XDG_SESSION_ID"):
        env["XDG_SESSION_ID"] = os.environ["XDG_SESSION_ID"]
    for key, value in env.items():
        argv += ["--setenv", key, value]
    return argv + ["--remount-ro", "/", "--chdir", "/bench/cwd", "--", *inner]


def prepare(directory):
    directory.mkdir(mode=0o700)
    for part in ("home", "config/cosmo", "state", "cache", "data/applications", "ipc", "cwd", "notes"):
        (directory / part).mkdir(mode=0o700, parents=True)


def agent_package(entry):
    for parent in entry.parents:
        manifest = parent / "package.json"
        if manifest.is_file() and not manifest.is_symlink():
            package = json.loads(manifest.read_text(encoding="utf-8"))
            if package.get("name") == "@agent-sh/computer-use-linux":
                return parent
    raise RuntimeError("Could not find the desktop agent's npm package root")



def daemon_command(directory, options, desktop):
    sockets, display = desktop
    display = {**display, "PATH": "/bench-observe:/bench-node:/usr/bin:/bin",
               "RUST_LOG": "warn,cosmo_reason=info", "BENCH_TMUX": "/bench-bin/tmux-real"}
    agent = executable(options.agent)
    mounts = {
        "/bench-bin/cosmod": executable(options.cosmod),
        "/bench-bin/bench_windows": executable(options.windows),
        "/bench-bin/tmux-real": executable("tmux"),
        "/bench-observe": WRAPPERS,
    }
    if agent.suffix == ".js":
        package = agent_package(agent)
        mounts["/bench-agent"] = package
        nvm_node = next((p / "bin/node" for p in agent.parents if (p / "bin/node").is_file()), None)
        mounts["/bench-node/node"] = executable(options.node or (
            nvm_node if nvm_node and nvm_node.exists() else "node"
        ))
        agent_path = f"/bench-agent/{agent.relative_to(package).as_posix()}"
    else:
        mounts["/bench-agent/computer-use-linux"] = agent
        helper = agent.with_name("computer-use-linux-cosmic")
        if helper.is_file():
            mounts["/bench-agent/computer-use-linux-cosmic"] = helper.resolve(strict=True)
            display["COMPUTER_USE_LINUX_COSMIC_HELPER"] = "/bench-agent/computer-use-linux-cosmic"
        agent_path = "/bench-agent/computer-use-linux"

    (directory / "config/cosmo/config.ron").write_text(
        "(provider: " + json.dumps(options.provider) + ", model: " + json.dumps(options.model)
        + ', agent_command: "/bench-observe/observe.py", agent_args: '
        + json.dumps([agent_path, "mcp"]) + ", wake_word: false, "
        + 'tmux_session: "bench", log_filter: "warn",)\n', encoding="utf-8",
    )
    for name, kind in (("Notes", "notes"), ("Orders", "orders")):
        app = f"io.github.speerdo.Bench{name}"
        (directory / "data/applications" / f"{app}.desktop").write_text(
            f"[Desktop Entry]\nType=Application\nName=Bench {name}\n"
            f"Exec=/bench-bin/bench_windows {kind}\nStartupWMClass={app}\n",
            encoding="utf-8",
        )
    (directory / "calls.jsonl").touch(mode=0o600)
    return command(directory, ["/bench-bin/cosmod"], mounts, sockets, display)


@contextmanager
def fixture_command(directory, windows, desktop, mode):
    # Keep fixture file I/O in the same protected filesystem as the daemon.
    # Its runtime mount is separate so clients cannot discover the daemon
    # socket and the daemon cannot write fixture sockets.
    sockets, display = desktop
    with tempfile.TemporaryDirectory(prefix="caa5-fixture-") as runtime:
        yield command(directory, ["/bench-bin/bench_windows", mode, "/bench/notes"],
                      {"/bench-bin/bench_windows": windows}, sockets, display, Path(runtime))
