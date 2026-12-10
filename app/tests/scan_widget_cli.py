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

    # Widget notifications: read, sanitize control characters, mark one read, mark up-to/all read.
    now = int(time.time()) + 10
    with sqlite3.connect(db) as conn:
        conn.execute(
            "INSERT INTO notifications(kind,title,text,link,created_at) VALUES(?,?,?,?,?)",
            ("good_match", "Good match: <img src=x>\x00Dev", "91%, Acme\nInc", "match/7", now + 1),
        )
        conn.execute(
            "INSERT INTO notifications(kind,title,text,link,created_at) VALUES(?,?,?,?,?)",
            ("scan_failed", "The job scan failed", "No key.", "job_scan", now + 2),
        )
        conn.execute(
            "INSERT INTO notifications(kind,title,text,link,created_at) VALUES(?,?,?,?,?)",
            ("scan_finished", "Job scan: 2 new posts", "Scanned 1 search.", "job_scan", now + 3),
        )
    notes = json.loads(call("widget-notifications").stdout)
    assert notes["unread"] >= 3
    titles = [item["title"] for item in notes["items"]]
    assert "Good match: <img src=x>Dev" in titles
    assert all("\x00" not in item["title"] and "\n" not in item["text"] for item in notes["items"])
    newest_id = notes["items"][0]["id"]
    after_one = json.loads(call("widget-notifications-read", "--id", str(newest_id)).stdout)
    assert after_one["unread"] == notes["unread"] - 1
    assert after_one["items"][0]["read"] is True
    after_all = json.loads(call("widget-notifications-read", "--up-to", str(newest_id)).stdout)
    assert after_all["unread"] == 0
    assert all(item["read"] for item in after_all["items"])

    # Widget shortlist: includes id, supports rejecting a match and undoing rejection.
    with sqlite3.connect(db) as conn:
        conn.execute(
            "INSERT INTO matches(job_title,company,job_url,job_text,score,points,max_points,tag,created_at,ranking_score) VALUES(?,?,?,?,?,?,?,?,?,?)",
            ("Backend Dev", "Acme", "https://example.com/1", "desc", 0.95, 19, 20, "top", now + 1, 0.95),
        )
        conn.execute(
            "INSERT INTO matches(job_title,company,job_url,job_text,score,points,max_points,tag,created_at,ranking_score) VALUES(?,?,?,?,?,?,?,?,?,?)",
            ("Platform Dev", "Beta", "https://example.com/2", "desc", 0.88, 17, 20, "top", now + 2, 0.88),
        )
    shortlist = json.loads(call("widget-shortlist").stdout)
    assert [row["title"] for row in shortlist] == ["Backend Dev", "Platform Dev"]
    first_id = shortlist[0]["id"]
    after_reject = json.loads(call("widget-match-reject", "--id", str(first_id)).stdout)
    assert [row["title"] for row in after_reject] == ["Platform Dev"]
    after_undo = json.loads(call("widget-match-reject", "--id", str(first_id), "--undo").stdout)
    assert [row["title"] for row in after_undo] == ["Backend Dev", "Platform Dev"]
print("Linux cross-process status, gaming wait, pause/resume, scheduled snooze, manual stop, expiry, notifications and shortlist reject passed")
