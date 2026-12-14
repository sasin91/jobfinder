"""Linux smoke test: python3 tests/terminal_services.py target/debug/jobfinder."""
import http.client
import json
import os
from pathlib import Path
import pty
import select
import socket
import subprocess
import sys
import tempfile
import termios
import time


def request(port, method, path):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        conn.request(method, path)
        response = conn.getresponse()
        return response.status, response.read()
    finally:
        conn.close()


def wait_for(fd, marker):
    output = b""
    deadline = time.monotonic() + 15
    while marker not in output:
        if time.monotonic() > deadline:
            raise TimeoutError((marker, output[-500:]))
        if select.select([fd], [], [], 0.2)[0]:
            output += os.read(fd, 16384)


def listening(port):
    with socket.socket() as sock:
        return sock.connect_ex(("127.0.0.1", port)) == 0


binary = Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as folder:
    assert not listening(8766), "Close JobFinder before testing the fixed device port"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    db = Path(folder) / "test.sqlite"
    args = ["--database", db, "--port", str(port)]
    env = dict(os.environ, HOME=folder, XDG_CONFIG_HOME=folder, XDG_DATA_HOME=folder,
               XDG_STATE_HOME=folder, XDG_RUNTIME_DIR=folder, TERM="xterm-256color",
               DBUS_SESSION_BUS_ADDRESS="unix:path=" + folder + "/no-bus")
    master, slave = pty.openpty()
    termios.tcsetwinsize(slave, (40, 100))
    proc = subprocess.Popen([binary, *args], env=env, cwd=folder,
                            stdin=slave, stdout=slave, stderr=slave)
    os.close(slave)
    try:
        wait_for(master, b"Change PDF save folder")
        status, data = request(port, "GET", "/instance")
        assert status == 200 and json.loads(data)["database"] == str(db)
        status, data = request(port, "GET", "/job_scan/search_names")
        assert status == 200 and "searches" in json.loads(data)
        # Direct device requests must still be rejected without the tailnet host.
        status, data = request(8766, "POST", "/v1/device/hello")
        assert status == 403 and b"Tailscale" in data
        os.write(master, b"\x1b")
        wait_for(master, b"Shortlist & Dashboard")
        subprocess.run([binary, "task-manager", *args], env=env, check=True, timeout=5)
        wait_for(master, b"[Live (")
        subprocess.run([binary, "open", "joblog_extension", *args], env=env, check=True, timeout=5)
        wait_for(master, b"Copy unpacked folder path")
        os.write(master, b"\x1b")
        wait_for(master, b"Shortlist & Dashboard")
        other = Path(folder) / "other.sqlite"
        result = subprocess.run([binary, "--database", other, "--port", str(port)],
                                env=env, capture_output=True, timeout=5)
        assert result.returncode != 0 and not other.exists()
        os.write(master, b"q")
        assert proc.wait(timeout=10) == 0
        assert not listening(port) and not listening(8766)
    finally:
        os.close(master)
        if proc.poll() is None:
            proc.kill()
            proc.wait()
