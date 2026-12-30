#!/usr/bin/env python3
"""Exercise the bar in a private Niri session with synthetic data.

Run python tests/nested_bar.py target/release/vigil. In addition to the tools
for nested_lifecycle.py this uses grim and notify-send. Screenshots are saved
under target/desktop-test for manual layout inspection.
"""
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import time

sys.dont_write_bytecode = True
from nested_lifecycle import main, run_nested, wait_for

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target" / "desktop-test"


def request(command, **args):
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(7)
        client.connect("vigil.sock")
        client.sendall((json.dumps(dict(type=command, **args)) + "\n").encode())
        result = json.loads(client.makefile().readline())
        assert result["type"] != "error", result
        return result


def layers():
    return [layer["namespace"] for layer in json.loads(
        subprocess.check_output(["niri", "msg", "-j", "layers"]))]


def capture(name):
    time.sleep(0.5)
    subprocess.run(["grim", str(OUT / (name + ".png"))], check=True)


def resources(pid):
    proc = Path("/proc") / str(pid)
    named = 0
    for task in (proc / "task").iterdir():
        try:
            named += (task / "comm").read_text().strip() == "vigil"
        except FileNotFoundError:
            pass
    pss = {line.split(":")[0]: int(line.split()[1])
           for line in (proc / "smaps_rollup").read_text().splitlines()
           if line.startswith("Pss")}
    return named, pss["Pss_Anon"], pss["Pss"]


def timer_actions():
    timer = request("timer_start", label="Tea", duration_seconds=90)["timers"][0]
    for action in ["pause", "resume", "cancel"]:
        start = time.monotonic()
        result = request("context_execute", action=dict(type=f"{action}_timer", id=timer["id"]))
        elapsed = time.monotonic() - start
        assert elapsed < 1 and result.get("success"), (elapsed, result)
        print(f"Timer {action} took {elapsed * 1000:.1f} ms")
        remaining = request("timer_list")["timers"]
        if action == "cancel":
            assert not remaining
        else:
            assert (remaining[0]["target_epoch"] is None) == (action == "pause")
        if action == "pause":
            capture("paused")
    request("timer_start", label="Slow", duration_seconds=4)
    request("timer_start", label="Fast", duration_seconds=1)
    time.sleep(5)
    capture("completed")
    assert all(t["completed"] for t in request("timer_list")["timers"])
    # The dotfiles theme centres Clear ~36 px right of the island midpoint.
    if (ROOT.parent.parent / "bar" / "colors.css").exists():
        subprocess.run(["xdotool", "mousemove", "675", "20", "sleep", ".12", "click", "1"], check=True)
        wait_for(lambda: len(request("timer_list")["timers"]) == 1, "Clear button")
        assert request("timer_list")["timers"][0]["label"] == "Slow"


def reordered_workspaces():
    def focused():
        items = json.loads(subprocess.check_output(["niri", "msg", "-j", "workspaces"]))
        return next(item for item in items if item["is_focused"])

    for action in (["set-workspace-name", "One"], ["focus-workspace-down"],
                   ["set-workspace-name", "Two"], ["move-workspace-up"], ["focus-workspace", "3"]):
        subprocess.run(["niri", "msg", "action", *action], check=True)
        time.sleep(0.15)
    assert focused()["idx"] == 3
    capture("reordered")
    subprocess.run(["xdotool", "mousemove", "134", "20", "sleep", ".1", "click", "1"], check=True)
    wait_for(lambda: focused()["name"] == "One", "second workspace")
    assert focused()["idx"] == 2


def notifications():
    def notify(*args):
        return int(subprocess.check_output(["notify-send", "-p", *args]))

    def state():
        return request("notifications_get")["state"]

    transient = notify("-e", "-t", "500", "Temporary")
    time.sleep(1.3)
    assert all(n["id"] != transient for n in state()["items"])
    assert state()["unread_count"] == 0
    first = notify("Duplicate")
    second = notify("Duplicate")
    visible = [n for n in state()["items"] if n["duplicate_count"]]
    assert len(visible) == 1 and visible[0]["duplicate_count"] == 2, visible
    request("notification_dismiss", id=visible[0]["id"])
    wait_for(lambda: len(state()["items"]) == 1, "duplicate removal")
    remaining = state()["items"][0]
    assert remaining["id"] in {first, second} and remaining["duplicate_count"] == 1
    request("control_center_open", context="notifications")
    capture("inbox")
    assert state()["unread_count"] == 0
    request("control_center_close")
    request("notifications_clear")


def exercise(binary, niri):
    OUT.mkdir(parents=True, exist_ok=True)
    theme = ROOT.parent.parent / "bar"
    for name in ("style.css", "colors.css"):
        if (theme / name).exists():
            shutil.copyfile(theme / name, name)
    config = theme / "config.toml"
    if not config.exists():
        config = ROOT / "config.example.toml"
    Path("config.toml").write_text(config.read_text().replace("sound = true", "sound = false"))
    with (OUT / "run.log").open("w") as log:
        process = subprocess.Popen([binary, "--config", str(Path("config.toml").resolve())],
                                   env=dict(os.environ, G_DEBUG="fatal-criticals"),
                                   stdout=log, stderr=log)
        try:
            wait_for(lambda: "vigil" in layers(), "bar")
            subprocess.run(["xdotool", "key", "Escape"], check=True)
            timer_actions()
            for item in request("timer_list")["timers"]:
                request("timer_cancel", id=item["id"])
            if (theme / "colors.css").exists():
                reordered_workspaces()
            notifications()
            time.sleep(0.6)
            for page in ("overview", "clock", "audio", "power", "resources"):
                request("control_center_open", context=page)
                capture(page)
                print(page, resources(process.pid))
            request("control_center_close")
            time.sleep(0.9)
            baseline = resources(process.pid)
            print("Threads, anonymous PSS and total PSS (KiB)", baseline)
            for i in range(50):
                for hidden in [True, False]:
                    request("presentation_set", hidden=hidden)
                    wait_for(lambda: layers().count("vigil") == int(not hidden), "bar visibility")
                    time.sleep(0.18)
                if i % 5 == 4:
                    print("After", i + 1, "cycles", resources(process.pid))
            time.sleep(1)
            final = resources(process.pid)
            print("After settling", final)
            assert final[0] <= baseline[0] + 1
            assert final[1] - baseline[1] < 8192, "retained at least 8 MiB after warmup"
            config_path = Path("config.toml")
            original = config_path.read_text()
            old_modules = original[original.index("[modules]"):original.index("[freshness]")]
            config_path.write_text(original.replace(old_modules, '[modules]\nfull = ["clock"]\n'))
            process.send_signal(signal.SIGHUP)
            time.sleep(1.1)
            capture("minimal")
            assert "vigil" in layers()
            config_path.write_text(original)
            process.send_signal(signal.SIGHUP)
            time.sleep(1.1)
            capture("restored")
            assert (OUT / "minimal.png").read_bytes() != (OUT / "restored.png").read_bytes()
            assert process.poll() is None and niri.poll() is None
            print("PASS")
        finally:
            process.terminate()
            process.wait(timeout=10)


if __name__ == "__main__":
    executable = Path(sys.argv[1]).resolve()
    if sys.argv[2:] == ["--nested"]:
        run_nested(executable, exercise)
    else:
        main(executable, __file__)
