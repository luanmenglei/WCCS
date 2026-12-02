"""Explicit Windows transport check. Uses only temporary identities and IPv4 loopback."""
import argparse
import base64
import hashlib
import importlib.util
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import secrets
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager

TOOL = Path(__file__).resolve().parents[1] / "site-tool.py"


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply(self, value):
        data = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.server.requests.append(self.path)
        if self.path == "/api/ready":
            assert not self.headers.get("Authorization")
            self.reply({"service": "wccs", "ready": True})
        elif self.path == "/api/device/control":
            key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
            self.send_response(101)
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
            self.send_header("Sec-WebSocket-Protocol", "wccs-control-v1")
            self.end_headers()
            self.connection.settimeout(5)
            head = self.rfile.read(2)
            assert len(head) == 2 and head[0] == 0x81 and head[1] & 128
            length = head[1] & 127
            if length in (126, 127):
                length = int.from_bytes(self.rfile.read(2 if length == 126 else 8), "big")
            assert length <= 65536
            mask = self.rfile.read(4)
            poll = json.loads(bytes(v ^ mask[i % 4] for i, v in enumerate(self.rfile.read(length))))
            if poll["protocol_version"] == 1 and self.headers["Authorization"] == "Bearer " + self.server.credential:
                self.server.control.set()
            self.close_connection = True
        else:
            self.reply({})

    def do_POST(self):
        self.server.requests.append(self.path)
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.path == "/api/device/heartbeat":
            if self.headers["Authorization"] == "Bearer " + self.server.credential:
                self.server.heartbeat.set()
            self.reply({"protocol_version": 1, "server_time": int(time.time()), "job": None})
        else:
            self.reply({})


@contextmanager
def endpoint(ip, certs, credential):
    http = ThreadingHTTPServer((ip, 443), Handler)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(certs / "server.crt", certs / "server.key")
    http.socket = context.wrap_socket(http.socket, server_side=True)
    http.credential = credential
    http.requests = []
    http.heartbeat = threading.Event()
    http.control = threading.Event()
    thread = threading.Thread(target=http.serve_forever, daemon=True)
    thread.start()
    try:
        yield http
    finally:
        http.shutdown()
        http.server_close()
        thread.join()


def notify(source):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind((source, 0))
        sock.sendto(b"WCCS-DISCOVER/1", ("127.0.0.1", 48731))


def until(condition, action, seconds=90):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        action()
        if condition():
            return
        time.sleep(.3)
    raise AssertionError("Timed out waiting for discovery or authenticated HTTPS/WSS")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binaries", required=True, type=Path)
    args = parser.parse_args()
    exe = args.binaries.resolve() / "wccs-agent.exe"
    with tempfile.TemporaryDirectory(prefix="wccs-site-transport-") as temporary:
        root = Path(temporary)
        for label in ("correct", "other"):
            subprocess.run([sys.executable, TOOL, "init-ca", "--output", root / label], check=True)
            subprocess.run([sys.executable, TOOL, "issue-server", "--authority", root / label,
                            "--output", root / (label + "-leaf")], check=True)
        # The same CA can also issue an admin-only leaf. It cannot identify the fixed service name.
        wrong_name = root / "wrong-name"
        wrong_name.mkdir()
        spec = importlib.util.spec_from_file_location("site_tool", TOOL)
        tool = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(tool)
        ext = wrong_name / "extensions.cnf"
        ext.write_text("basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:admin.invalid\n")
        tool.openssl("req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                     "-noenc", "-subj", "/CN=admin.invalid", "-keyout", wrong_name / "server.key",
                     "-out", wrong_name / "request.csr")
        tool.openssl("x509", "-req", "-in", wrong_name / "request.csr", "-CA", root / "correct/ca.crt",
                     "-CAkey", root / "correct/ca.key", "-set_serial", "2", "-days", "1", "-sha256",
                     "-extfile", ext, "-out", wrong_name / "server.crt")
        identity = root / "device.json"
        identity.write_text(json.dumps({"server": "https://wccs-site.invalid", "device_id": "local-test",
                                        "enrollment_token": secrets.token_hex(32)}))
        credential = secrets.token_hex(32)
        identity.with_suffix(".credential").write_text(credential)
        identity.with_suffix(".site-ca.der").write_bytes(
            ssl.PEM_cert_to_DER_cert((root / "correct/ca.crt").read_text()))
        cache = identity.with_suffix(".discovery.ip")
        with (endpoint("127.0.0.22", root / "other-leaf", credential) as wrong,
              endpoint("127.0.0.23", wrong_name, credential) as other_name):
            with (root / "host.log").open("wb") as log:
                host = subprocess.Popen([exe, "--foreground", "--identity", identity, "--session-exe",
                                         exe.with_name("wccs-session.exe"), "--test-mode"], stdout=log, stderr=log)
                try:
                    for candidate in ("127.0.0.22", "127.0.0.23"):
                        for _ in range(12):
                            assert host.poll() is None
                            notify(candidate)
                            time.sleep(.3)
                        assert not cache.exists() and not wrong.requests and not other_name.requests
                    for ip in ("127.0.0.20", "127.0.0.21"):
                        with endpoint(ip, root / "correct-leaf", credential) as right:
                            until(lambda: right.heartbeat.is_set() and right.control.is_set(), lambda: notify(ip))
                            assert cache.read_text() == ip
                    # Reusing a previously trusted IP still requires the site CA for every connection.
                    cache.write_text("127.0.0.22")
                finally:
                    host.terminate()
                    host.wait(timeout=10)
            result = subprocess.run([exe, "--identity", identity, "--once"], capture_output=True)
            assert result.returncode != 0 and not wrong.requests
        print("Passed: two authenticated HTTPS heartbeats and WSS polls on different IPs; foreign CA and wrong service name rejected.")


if __name__ == "__main__":
    main()
