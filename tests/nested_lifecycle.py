#!/usr/bin/env python3
"""Exercise delayed discovery and Quick Settings on an isolated Wayland desktop.

Run with python tests/nested_lifecycle.py target/debug/vigil. Requires Niri,
xvfb-run, dbus-run-session, and xdotool. A synthetic Hyprland event socket
makes disconnect, reconnect and hotplug deterministic without real monitors.
"""
from pathlib import Path
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import time


def wait_for(predicate, description, timeout=6):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = predicate()
        if result:
            return result
        time.sleep(0.03)
    raise AssertionError(f"Timed out waiting for {description}")


def snapshot(outputs):
    monitors = []
    workspaces = []
    for index, name in enumerate(outputs, start=1):
        monitors.append({"name": name, "focused": index == 1, "activeWorkspace": {"id": index}})
        workspaces.append({"id": index, "name": str(index), "monitor": name})
    for key, value in [("monitors", monitors), ("workspaces", workspaces),
                       ("clients", []), ("devices", {"keyboards": []})]:
        Path(key).write_text(json.dumps(value))


def exercise(binary, niri):
    def layers(namespace="vigil"):
        assert niri.poll() is None
        values = json.loads(subprocess.check_output(["niri", "msg", "--json", "layers"]))
        return [layer for layer in values if layer["namespace"] == namespace]

    def settings():
        return sorted(surface["layer"] for surface in layers("vigil-control-center"))

    def open_settings():
        subprocess.run([binary, "control-center", "open"], check=True, timeout=8,
                       stdout=subprocess.DEVNULL)
        wait_for(lambda: settings() == ["Overlay", "Top"], "panel over click-away target")
        time.sleep(0.45)

    def queries():
        return Path("queries").read_text().splitlines()

    Path("queries").touch()
    Path("hypr/test").mkdir(parents=True)
    Path("hyprctl").write_text("""#!/bin/sh
set -eu
[ "$1" = -j ]
echo "$2" >> queries
while [ ! -e ready ]; do sleep .02; done
cat "$2"
""")
    Path("hyprctl").chmod(0o700)
    Path("config.toml").write_text(
        'primary_output = "DP-3"\n[notifications]\nenabled = false\n'
        '[retry_backoff]\ncompositor_seconds = 3\n')
    env = dict(os.environ, NIRI_SOCKET="", HYPRLAND_INSTANCE_SIGNATURE="test",
               WAYLAND_DEBUG="client", PATH=str(Path.cwd()) + ":" + os.environ["PATH"])
    initial = ["monitors", "workspaces", "clients", "devices"]
    with socket.socket(socket.AF_UNIX) as server, Path("vigil.log").open("w") as log:
        server.bind("hypr/test/.socket2.sock")
        server.listen()
        server.settimeout(8)
        snapshot(["winit", "DP-3"])  # Only winit actually exists in GDK.
        process = subprocess.Popen([binary, "--config", "config.toml"], env=env,
                                   stdout=log, stderr=log)
        try:
            with server.accept()[0] as stream:
                wait_for(lambda: queries() and Path("vigil.sock").exists(), "control socket")
                time.sleep(0.5)
                assert process.poll() is None and not layers()
                assert queries() == ["monitors"], queries()
                start = time.monotonic()
                Path("ready").touch()
                wait_for(lambda: len(layers()) == 1, "delayed first layer")
                print(f"Mapped after discovery in {(time.monotonic() - start) * 1000:.0f} ms")
                assert queries() == initial, queries()
                open_settings()
                subprocess.run(["xdotool", "mousemove", "90", "240", "click", "1"], check=True)
                wait_for(lambda: not settings(), "outside click to dismiss")
                snapshot(["winit"])
                stream.sendall(b"monitorremoved>>DP-3\nmonitorremovedv2>>2,DP-3,Test\n")
                wait_for(lambda: len(queries()) >= 6, "topology refresh")
                open_settings()
                subprocess.run(["xdotool", "key", "Escape"], check=True)
                wait_for(lambda: not settings(), "Escape to dismiss")
                assert queries() == initial + initial[:2], queries()
                snapshot([])

            start = time.monotonic()
            with server.accept()[0] as stream:
                elapsed = time.monotonic() - start
                assert elapsed >= 2.9, f"Unexpected reconnect after {elapsed:.3f}s"
                wait_for(lambda: not layers(), "empty snapshot to clear stale monitors")
                assert queries() == initial + initial[:2] + initial, queries()
                snapshot(["winit"])
                stream.sendall(b"monitoraddedv2>>1,winit,Virtual\nmonitoradded>>winit\n")
                wait_for(lambda: len(layers()) == 1, "output rediscovery after reconnect")
                open_settings()
                subprocess.run(["xdotool", "mousemove", "90", "20", "click", "1"], check=True)
                wait_for(lambda: not settings(), "click on bar to dismiss")
                assert queries() == (initial + initial[:2]) * 2, queries()
                assert process.poll() is None
            trace = Path("vigil.log").read_text()
            assert trace.count(", 0, 1, 1, 4, 0)") == 3, "missing 1x1 transparent buffers"
            assert "New application windows must be added" not in trace
            assert trace.count(".set_keyboard_interactivity(1)") >= 3
            assert len(re.findall(r"wl_keyboard#\d+\.leave\(", trace)) >= 3, "keyboard retained"
            print(f"PASS: one listener, {elapsed:.2f}s reconnect, hotplug and three dismissals")
        finally:
            process.terminate()
            process.wait(timeout=10)


def run_nested(binary, run=exercise):
    Path("niri.kdl").touch()
    with Path("niri.log").open("w") as log:
        niri = subprocess.Popen(["niri", "-c", "./niri.kdl"], stdout=log, stderr=log)
        try:
            ipc = wait_for(lambda: next(Path.cwd().glob("niri.*.sock"), None), "nested Niri")
            os.environ["NIRI_SOCKET"] = str(ipc)
            os.environ["WAYLAND_DISPLAY"] = ipc.name.split(".")[1]
            subprocess.run(["xdotool", "search", "--name", "niri", "windowfocus"], check=True)
            run(binary, niri)
        except Exception:
            for path in [Path("niri.log"), Path("vigil.log")]:
                if path.exists():
                    print(path.read_text()[-2400:], file=sys.stderr)
            raise
        finally:
            niri.terminate()
            niri.wait(timeout=10)


def main(binary, script=__file__):
    with tempfile.TemporaryDirectory(prefix="vigil-test-") as directory:
        root = Path(directory)
        (root / "home").mkdir()
        (root / "bus.conf").write_text(
            '<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>'
            '<policy context="default"><allow send_destination="*" />'
            '<allow receive_sender="*" /><allow own="*" /></policy></busconfig>')
        env = dict(PATH=os.environ["PATH"], HOME=str(root / "home"), XDG_RUNTIME_DIR=directory,
                   GTK_A11Y="none", GDK_BACKEND="wayland", GSK_RENDERER="cairo",
                   LIBGL_ALWAYS_SOFTWARE="1", LP_NUM_THREADS="2", GIO_USE_VFS="local",
                   DBUS_SYSTEM_BUS_ADDRESS=f"unix:path={directory}/missing")
        subprocess.run(["xvfb-run", "-a", "-s", "-screen 0 1600x1000x24 -nolisten tcp",
                        "dbus-run-session", "--config-file", "bus.conf", "--",
                        sys.executable, str(Path(script).resolve()), str(binary), "--nested"],
                       cwd=directory, env=env, check=True, timeout=60)


if __name__ == "__main__":
    executable = Path(sys.argv[1]).resolve()
    if sys.argv[2:] == ["--nested"]:
        run_nested(executable)
    else:
        main(executable)
