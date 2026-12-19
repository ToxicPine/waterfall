#!/usr/bin/env python3
"""Offline example client and acceptance test. Run from the repository root."""
import base64
import json
import os
from pathlib import Path
import queue
import subprocess as sp
import sys
import tempfile
import threading
import time

APP = "io.github.ToxicPine.Waterfall"


class Client:
    """One bridge per client. No reconnect or replay, including on revocation."""

    def __init__(self):
        self.proc = sp.Popen([sys.argv[2], "rpc"], stdin=sp.PIPE, stdout=sp.PIPE,
                             text=True, encoding="utf-8")
        self.inbox = queue.Queue()
        self.events = []
        self.sequence = 0
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.proc.stdout:
            self.inbox.put(json.loads(line))
        self.inbox.put(None)

    def close(self):
        self.proc.stdin.close()
        assert self.proc.wait(timeout=4) == 0

    def send(self, method, **params):
        self.sequence += 1
        request = dict(jsonrpc="2.0", id=self.sequence, method=method)
        if params:
            request["params"] = params
        print(json.dumps(request), file=self.proc.stdin, flush=True)

    def receive(self):
        obj = self.inbox.get(timeout=5)
        assert obj and obj["jsonrpc"] == "2.0", obj
        return obj

    def response(self, error=None):
        while True:
            msg = self.receive()
            if "id" in msg:
                assert msg["id"] == self.sequence, msg
                if error:
                    assert msg["error"]["data"]["reason"] == error, msg
                    return
                assert "result" in msg, msg
                return msg["result"]
            self.events.append(msg)

    def call(self, method, error=None, **params):
        self.send(method, **params)
        return self.response(error)

    def event(self, method):
        while True:
            msg = self.events.pop(0) if self.events else self.receive()
            assert "id" not in msg, msg
            if msg["method"] == method:
                return msg["params"]


def action(name):
    sp.run(["gapplication", "action", APP, name], check=True, timeout=3)


def until(condition):
    deadline = time.monotonic() + 6
    while not condition():
        assert time.monotonic() < deadline, condition
        time.sleep(.04)


def launch():
    app = sp.Popen([sys.argv[1], "--exact", "desktop::offline::desktop",
                    "--ignored", "--nocapture"], stderr=open("desktop.log", "a"))
    sp.run(["gdbus", "wait", "--session", "--timeout", "6", APP], check=True)
    until(lambda: "test-control" in sp.check_output(
        ["gdbus", "call", "--session", "--dest", APP, "--object-path",
         "/" + APP.replace(".", "/"), "--method", "org.gtk.Actions.List"], text=True))
    return app


def toggle(client, key, value):
    action("test-" + key)
    until(lambda: client.call("capabilities")[key] is value)


def pill_window():
    return sp.check_output(["xdotool", "search", "--onlyvisible", "--sync",
                              "--limit", "1", "--name", "^Waterfall$"], text=True, timeout=4).strip()


def pill_size():
    window = pill_window()
    geometry = sp.check_output(["xdotool", "getwindowgeometry", "--shell", window], text=True)
    values = dict(line.split("=", 1) for line in geometry.splitlines())
    return int(values["WIDTH"]), int(values["HEIGHT"])


def check_rpc_errors():
    rpc = [sys.argv[2], "rpc"]
    bad = sp.run(rpc, input=b"private\xff\n", capture_output=True, timeout=5)
    assert bad.returncode and b"Reading RPC input" in bad.stderr, bad
    assert not bad.stdout and b"private" not in bad.stderr
    with open("/dev/full", "wb") as full:
        request = b'{"jsonrpc":"2.0","method":"capabilities","id":1}\n'
        bad = sp.run(rpc, input=request, stdout=full, stderr=sp.PIPE, timeout=5)
        assert bad.returncode and b"Writing RPC output" in bad.stderr, bad


def check():
    Path(".config/waterfall").mkdir(parents=True)
    Path(".config/waterfall/config.toml").write_text("mic = true\n")
    app = launch()
    observer, controller = Client(), Client()
    observer.call("state.get", "permission_denied")
    observer.call("screen.snapshot", "permission_denied")
    observer.call("control.acquire", "permission_denied")
    for key in ("observation", "control"):
        toggle(observer, key, True)
    original = pill_size()
    check_rpc_errors()
    observer.call("events.subscribe")
    action("test-deny-control")
    action("toggle")
    until(lambda: observer.call("state.get")["phase"] == "blocked")
    opening = observer.event("session.changed")
    blocked = observer.event("session.changed")
    assert opening["phase"] == "connecting" and "failure" not in opening
    assert blocked["phase"] == "blocked" and blocked["failure"] == "desktop_permission"
    assert opening["session_id"] and opening["session_id"] == blocked["session_id"]
    controller.call("control.acquire", "not_ready")
    observer.call("screen.snapshot", "permission_denied")
    assert pill_size() == original
    # The state signal can arrive before GTK finishes revealing the pill.
    sp.run(["xdotool", "mousemove", "--window", pill_window(), "22", "21",
            "sleep", ".3", "click", "1"], check=True)
    until(lambda: observer.call("state.get")["phase"] == "live")
    action("toggle")
    until(lambda: observer.call("state.get")["phase"] == "idle")
    while True:
        event = observer.event("session.changed")
        assert "failure" not in event
        if event["phase"] == "idle":
            break
    lease = controller.call("control.acquire")["lease_id"]
    observer.call("control.acquire", "busy")
    observer.call("session.start", "invalid_lease", lease_id=lease)
    controller.call("session.confirm", "method_not_found", lease_id=lease, approved=True)
    controller.call("settings.set", "method_not_found", observation=True)
    controller.call("session.start", lease_id=lease)
    until(lambda: observer.call("state.get")["phase"] == "live")
    session = observer.call("state.get")["session_id"]
    assert session
    controller.call("session.mute", lease_id=lease, muted=True)
    assert observer.call("state.get")["muted"]
    time.sleep(.2)
    assert pill_size() == original
    print("Pill size before and during attachment", original)
    for n, method in enumerate(("session.submit", "session.context"), start=1):
        receipt = controller.call(method, lease_id=lease, text="First" if n == 1 else "Redirect")
        assert observer.event("input.accepted")["submission_id"] == receipt["submission_id"]
        if n == 2:
            assert observer.event("task.changed")["task"]["phase"] == "removed"
        change = observer.event("task.changed")
        assert change["session_id"] == session
        task = change["task"]
        assert task == dict(task_id=n, phase="active", hidden=False, submission_id=receipt["submission_id"])
    toggle(observer, "screenshots", True)
    jpeg = observer.call("screen.snapshot")["jpeg_base64"]
    assert base64.b64decode(jpeg, validate=True).startswith(b"\xff\xd8")
    controller.call("session.submit", lease_id=lease, text="stall")
    until(lambda: "peer paused" in Path("desktop.log").read_text())
    controller.send("screen.snapshot")
    until(lambda: Path("desktop.log").read_text().count("snapshot pending") == 2)
    action("stop")
    controller.response("force_stop")
    revoked = controller.event("control.revoked")
    stop = observer.event("control.force_stopped")
    assert revoked == dict(lease_id=lease, reason="force_stop", event_id=stop["event_id"])
    controller.call("session.start", "force_stop", lease_id=lease)
    controller.call("control.acquire", "force_stop")
    toggle(observer, "control", True)
    until(lambda: observer.call("state.get")["phase"] == "idle")
    ended = observer.event("session.changed")
    while ended["phase"] != "idle":
        ended = observer.event("session.changed")
    assert ended["session_id"] == session
    grant = controller.call("control.acquire")
    assert grant["last_force_stop"] == stop
    fresh = grant["lease_id"]
    assert fresh != lease
    controller.call("session.start", "force_stop", lease_id=lease)
    controller.call("session.start", lease_id=fresh)
    until(lambda: observer.call("state.get")["phase"] == "live")
    controller.call("session.submit", lease_id=fresh, text="stall")
    until(lambda: Path("desktop.log").read_text().count("peer paused") == 2)
    for _ in range(5):
        controller.call("session.submit", lease_id=fresh, text="must be discarded")
    controller.close()
    until(lambda: observer.call("state.get")["phase"] == "idle")
    observer.close()
    action("stop")
    until(lambda: Path(".local/state/waterfall/control.toml").read_text().count("stopped = true"))
    action("quit")
    assert app.wait(timeout=6) == 0
    app = launch()
    action("test-control")
    controller, observer = Client(), Client()
    until(lambda: controller.call("capabilities")["control"])
    status = controller.call("control.status", lease_id=fresh)
    assert status["revoked"] == dict(lease_id=fresh, reason="controller_lost")
    missed = observer.call("state.get")["last_force_stop"]
    assert status["last_force_stop"] == missed and missed["event_id"] != stop["event_id"]
    controller.call("session.start", "controller_lost", lease_id=fresh)
    assert Path("desktop.log").read_text().count("input received") == 2
    toggle(observer, "observation", False)
    observer.call("events.subscribe", "permission_denied")
    lease = controller.call("control.acquire")["lease_id"]
    action("stop")
    assert controller.event("control.revoked")["reason"] == "force_stop"
    controller.call("control.acquire", "force_stop")
    assert controller.call("control.status", lease_id=lease)["revoked"]["reason"] == "force_stop"
    toggle(controller, "control", True)
    lease = controller.call("control.acquire")["lease_id"]
    toggle(observer, "control", False)
    assert controller.event("control.revoked")["reason"] == "permission_withdrawn"
    controller.call("session.start", "permission_withdrawn", lease_id=lease)
    toggle(controller, "control", True)
    lease = controller.call("control.acquire")["lease_id"]
    controller.call("session.start", lease_id=lease)
    until(lambda: "((true," in sp.check_output(
        ["gdbus", "call", "--session", "--dest", APP, "--object-path",
         "/" + APP.replace(".", "/"), "--method", "org.gtk.Actions.Describe", "command"], text=True))
    action("command")
    assert controller.event("control.revoked")["reason"] == "local_takeover"
    controller.call("session.start", "local_takeover", lease_id=lease)
    controller.close()
    observer.close()
    action("quit")
    assert app.wait(timeout=6) == 0
    sp.run(["bash", str(Path(__file__).with_name("test-desktop.sh")),
            "--private-display", "--live-editor"], check=True,
           env=dict(os.environ, WATERFALL_TEST_BINARY=sys.argv[1]))
    print("Offline orchestration passed")


def isolated():
    sp.run(["cargo", "build", "--locked", "--offline", "--bin", "waterfall"], check=True)
    artifacts = sp.check_output(["cargo", "test", "--locked", "--offline", "--lib",
                                 "--no-run", "--message-format=json"], text=True)
    unit = next(o["executable"] for o in map(json.loads, artifacts.splitlines())
                if o.get("executable") and o["profile"]["test"])
    binary = Path(os.environ.get("CARGO_TARGET_DIR", "target")).resolve() / "debug/waterfall"
    with tempfile.TemporaryDirectory() as home:
        env = dict(HOME=home, XDG_RUNTIME_DIR=home, XDG_CONFIG_DIRS=home,
                   PATH=os.environ.get("WATERFALL_TEST_PATH", "/usr/bin:/bin"),
                   FONTCONFIG_FILE=os.environ.get("WATERFALL_TEST_FONTCONFIG_FILE",
                                                  os.environ.get("FONTCONFIG_FILE", "/etc/fonts/fonts.conf")),
                   WATERFALL_ACCESS_TOKEN="offline-test", GSK_RENDERER="cairo",
                   GDK_BACKEND="x11", GTK_A11Y="none")
        if schemas := os.environ.get("WATERFALL_TEST_SCHEMA_DIR"):
            env["GSETTINGS_SCHEMA_DIR"] = schemas
        bus = ["dbus-run-session"]
        if config := os.environ.get("WATERFALL_TEST_DBUS_CONFIG"):
            bus.append("--config-file=" + config)
        try:
            sp.run([*bus, "--", "xvfb-run", "-a", sys.executable,
                    str(Path(__file__).resolve()), unit, str(binary)], cwd=home,
                   env=env, check=True, timeout=95)
        except Exception:
            print(Path(home, "desktop.log").read_text(), file=sys.stderr)
            raise


if __name__ == "__main__":
    isolated() if len(sys.argv) == 1 else check()
