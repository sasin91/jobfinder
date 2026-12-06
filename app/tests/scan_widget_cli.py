"""Linux smoke test: python3 tests/scan_widget_cli.py target/debug/jobfinder."""
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import time

binary = Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as folder:
    root = Path(folder)
    db = root / "synthetic.sqlite"
    env = {**os.environ, "HOME": folder, "XDG_CONFIG_HOME": str(root / "config"),
           "XDG_DATA_HOME": str(root / "data"), "XDG_RUNTIME_DIR": folder,
           "DBUS_SESSION_BUS_ADDRESS": "unix:path=" + str(root / "no-bus"),
           "HTTP_PROXY": "http://127.0.0.1:1", "HTTPS_PROXY": "http://127.0.0.1:1",
           "ALL_PROXY": "http://127.0.0.1:1", "NO_PROXY": ""}
    def cmd(*args):
        return [binary, *args, "--database", db]

    def call(*args, check=True):
        return subprocess.run(cmd(*args), env=env, capture_output=True, text=True,
                              check=check, timeout=30)

    def status():
        return json.loads(call("scan-status").stdout)

    @contextmanager
    def running_scan(flag):
        process = subprocess.Popen(cmd("scan", flag), env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            yield process
        finally:
            if process.poll() is None:
                process.kill()
            process.communicate()

    def wait_until(predicate):
        until = time.monotonic() + 15
        while time.monotonic() < until:
            if predicate():
                return
            time.sleep(.1)
        raise AssertionError(status())

    def wait_for(origin, process):
        until = time.monotonic() + 20
        while time.monotonic() < until:
            if process.poll() is not None:
                raise AssertionError(process.communicate())
            if status()["origin"] == origin:
                return
            time.sleep(.1)
        raise AssertionError(status())

    # Normal CLI creates the schema and stops before scanning without a model.
    assert call("scan", "--manual", check=False).returncode != 0
    assert status() == dict(origin=None, started_at=None, last_provider=None, snoozed_until=None,
                            activity=None, paused=False, stopping=False)
    steam = root / ".steam/registry.vdf"
    steam.parent.mkdir()
    steam.write_text('"RunningAppID" "570"\n')
    with sqlite3.connect(db) as conn:
        conn.execute("INSERT INTO llm_keys(provider,model,created_at,updated_at) VALUES('openai','fixture',1,1)")
    with running_scan("--scheduled") as scan:
        wait_for("scheduled", scan)
        wait_until(lambda: status()["activity"]["waiting_for_game"])
        call("scan-pause")
        assert status()["paused"]
        # The scan owner picks up the request and reports it across processes.
        wait_until(lambda: status()["activity"]["paused"])
        call("scan-resume")
        wait_until(lambda: not status()["paused"])
        snoozed = json.loads(call("scan-snooze").stdout)
        assert abs(snoozed["snoozed_until"] - time.time() - 3600) < 5
        scan.communicate(timeout=15)
    assert status()["origin"] is None
    assert call("scan", "--scheduled").stdout.strip() == "Scheduled scans are snoozed."
    # A desktop with manual gaming enabled holds this lock for its lifetime.
    steam.unlink()
    manual_game = open(str(db) + ".gaming.lock", "w")
    fcntl.flock(manual_game, fcntl.LOCK_EX)
    with running_scan("--manual") as scan:
        wait_for("manual", scan)
        call("scan-snooze")
        time.sleep(2.5)
        assert status()["origin"] == "manual" and scan.poll() is None
        call("scan-stop")
        scan.communicate(timeout=15)
        assert status()["origin"] is None
        manual_game.close()
    with sqlite3.connect(db) as conn:
        conn.execute("UPDATE scan_preferences SET snooze_until=unixepoch()-1")
    assert status()["snoozed_until"] is None
    restarted = call("scan", "--scheduled", check=False)
    assert restarted.returncode != 0 and "snoozed" not in restarted.stdout.lower()
print("Linux cross-process status, gaming wait, pause/resume, scheduled snooze, manual stop and expiry passed")
