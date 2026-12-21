import base64
import json
import sys
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))

from orosbox import (  # noqa: E402
    APIError,
    AuthError,
    Client,
    NetworkPolicy,
    NetworkRule,
    NotFoundError,
    QuotaExceededError,
    Sandbox,
)


class FakeHandler(BaseHTTPRequestHandler):
    server_version = "Fake/1.0"

    def log_message(self, *args):
        pass

    def _read_body(self):
        length = int(self.headers.get("Content-Length", "0") or 0)
        raw = self.rfile.read(length) if length else b""
        if not raw:
            return None
        try:
            return json.loads(raw.decode("utf-8"))
        except json.JSONDecodeError:
            return raw.decode("utf-8", errors="replace")

    def _send(self, status, body=None):
        payload = b"" if body is None else json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        if payload:
            self.wfile.write(payload)

    def do_POST(self):
        body = self._read_body()
        self.server.requests.append(("POST", self.path, {k.lower(): v for k, v in self.headers.items()}, body))
        if self.path == "/v1/sandboxes":
            self._send(201, {"sandbox_id": "s1", "node_id": "n1", "proxy_url": "http://p"})
        elif self.path == "/v1/sandboxes/s1/exec":
            self._send(200, {"exit_code": 0, "stdout": "hi\n", "stderr": ""})
        elif self.path == "/v1/sandboxes/s1/pause":
            self._send(200, {"id": "s1", "status": "paused"})
        elif self.path == "/v1/sandboxes/s1/resume":
            self._send(200, {"id": "s1", "status": "running"})
        elif self.path == "/v1/sandboxes/s1/files/read":
            self._send(200, {"content": base64.b64encode(b"hello").decode("ascii")})
        elif self.path == "/v1/sandboxes/s1/files/write":
            self._send(200, {"ok": True})
        elif self.path == "/v1/sandboxes/s1/files/list":
            self._send(200, {"entries": [{"path": "/tmp/a.txt", "is_dir": False, "size": 5}]})
        elif self.path == "/v1/sandboxes/s1/files/delete":
            self._send(204)
        elif self.path == "/v1/sandboxes/s1/pty":
            self._send(200, {"pty_id": "pty-1", "sandbox_id": "s1"})
        elif self.path == "/v1/sandboxes/s1/pty/pty-1/read":
            self._send(200, {
                "data": base64.b64encode(b"hello\r\n").decode("ascii"),
                "closed": False,
                "exit_code": 0,
            })
        elif self.path == "/v1/sandboxes/s1/pty/pty-1/write":
            self._send(200, {"ok": True})
        elif self.path == "/v1/sandboxes/s1/pty/pty-1/resize":
            self._send(200, {"ok": True})
        elif self.path == "/v1/error/auth":
            self._send(401, {"error": "invalid API key"})
        elif self.path == "/v1/error/notfound":
            self._send(404, {"error": "sandbox not found"})
        elif self.path == "/v1/error/quota":
            self._send(429, {"error": "team concurrency limit reached"})
        elif self.path == "/v1/error/server":
            self._send(500, {"error": "boom"})
        else:
            self._send(404, {"error": "not found"})

    def do_GET(self):
        self.server.requests.append(("GET", self.path, {k.lower(): v for k, v in self.headers.items()}, None))
        if self.path == "/v1/error/auth":
            self._send(401, {"error": "invalid API key"})
        elif self.path == "/v1/error/notfound":
            self._send(404, {"error": "sandbox not found"})
        elif self.path == "/v1/error/server":
            self._send(500, {"error": "boom"})
        elif self.path == "/v1/sandboxes/s1":
            self._send(200, {
                "id": "s1",
                "team_id": "default",
                "template_id": "alpine",
                "node_id": "n1",
                "sandbox_ip": "10.0.0.2",
                "proxy_url": "http://p",
                "cpu_millicores": 1000,
                "memory_mb": 512,
                "status": "running",
                "created_at": "2026-01-01T00:00:00Z",
            })
        elif self.path == "/v1/sandboxes":
            self._send(200, [
                {"id": "s2", "team_id": "team-a", "template_id": "alpine", "status": "running",
                 "created_at": "2026-01-01T00:00:02Z"},
                {"id": "s1", "team_id": "team-a", "template_id": "alpine", "status": "exited",
                 "exit_code": 7, "expires_at": "2026-01-01T00:10:00Z",
                 "created_at": "2026-01-01T00:00:01Z"},
            ])
        elif self.path == "/v1/nodes":
            self._send(200, [{
                "id": "n1",
                "address": "127.0.0.1:1",
                "status": "healthy",
                "sandbox_ids": ["s1"],
                "templates": ["alpine"],
            }])
        else:
            self._send(404, {"error": "not found"})

    def do_DELETE(self):
        self.server.requests.append(("DELETE", self.path, {k.lower(): v for k, v in self.headers.items()}, None))
        if self.path == "/v1/sandboxes/s1" or self.path == "/v1/sandboxes/s1/pty/pty-1":
            self._send(204)
        else:
            self._send(404, {"error": "not found"})


class ClientTest(unittest.TestCase):
    def setUp(self):
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), FakeHandler)
        self.server.requests = []
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.client = Client(
            f"http://127.0.0.1:{self.server.server_address[1]}",
            api_key="orosbox_test",
            team_id="team-a",
        )

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)

    def test_create_sandbox(self):
        info = self.client.create_sandbox(
            template_id="alpine",
            env={"A": "B"},
            command=["echo", "hi"],
            network_policy=NetworkPolicy(allow=(NetworkRule(host="example.com", port=443),)),
            secret_names=["API_KEY"],
            idempotency_key="idem-1",
        )
        self.assertEqual(info.id, "s1")
        self.assertEqual(info.template_id, "alpine")
        self.assertEqual(info.status, "running")

        method, path, headers, body = self.server.requests[0]
        self.assertEqual((method, path), ("POST", "/v1/sandboxes"))
        self.assertEqual(headers.get("x-api-key"), "orosbox_test")
        self.assertEqual(headers.get("x-team-id"), "team-a")
        self.assertEqual(headers.get("idempotency-key"), "idem-1")
        self.assertEqual(headers.get("content-type"), "application/json")
        self.assertEqual(body["template_id"], "alpine")
        self.assertEqual(body["env"], {"A": "B"})
        self.assertEqual(body["secret_names"], ["API_KEY"])
        self.assertEqual(body["network_policy"]["allow"][0]["host"], "example.com")

    def test_exec_string(self):
        result = self.client.exec("s1", "echo hi")
        self.assertEqual(result.exit_code, 0)
        self.assertEqual(result.stdout, "hi\n")
        _, _, _, body = self.server.requests[0]
        self.assertEqual(body["command"], ["/bin/sh", "-c", "echo hi"])

    def test_exec_list(self):
        self.client.exec("s1", ["echo", "hi"])
        _, _, _, body = self.server.requests[0]
        self.assertEqual(body["command"], ["echo", "hi"])

    def test_pause_resume(self):
        self.assertEqual(self.client.pause("s1").status, "paused")
        self.assertEqual(self.client.resume("s1").status, "running")

    def test_files(self):
        content = self.client.read_file("s1", "/tmp/a.txt")
        self.assertEqual(content, b"hello")

        self.client.write_file("s1", "/tmp/a.txt", b"hello", mode=0o600)
        _, _, _, body = self.server.requests[-1]
        self.assertEqual(body["path"], "/tmp/a.txt")
        self.assertEqual(base64.b64decode(body["content"]), b"hello")
        self.assertEqual(body["mode"], 0o600)

        entries = self.client.list_files("s1", "/tmp")
        self.assertEqual(len(entries), 1)
        self.assertEqual(entries[0].path, "/tmp/a.txt")
        self.assertFalse(entries[0].is_dir)
        self.assertEqual(entries[0].size, 5)

        self.client.delete_file("s1", "/tmp/a.txt")
        _, path, _, _ = self.server.requests[-1]
        self.assertEqual(path, "/v1/sandboxes/s1/files/delete")

    def test_pty(self):
        with Sandbox.from_id(self.client, "s1").pty(["/bin/sh"], rows=30, cols=100) as pty:
            self.assertEqual(pty.id, "pty-1")

            result = pty.read(timeout_ms=1000)
            self.assertEqual(result.data, b"hello\r\n")
            self.assertFalse(result.closed)

            pty.write(b"echo hi\n")
            pty.sendline("ls")
            pty.resize(40, 120)

        method, path, _, body = self.server.requests[-4]
        self.assertEqual((method, path), ("POST", "/v1/sandboxes/s1/pty/pty-1/write"))
        self.assertEqual(base64.b64decode(body["data"]), b"echo hi\n")
        _, path, _, body = self.server.requests[-3]
        self.assertEqual(path, "/v1/sandboxes/s1/pty/pty-1/write")
        self.assertEqual(base64.b64decode(body["data"]), b"ls\n")
        _, path, _, body = self.server.requests[-2]
        self.assertEqual(path, "/v1/sandboxes/s1/pty/pty-1/resize")
        self.assertEqual((body["rows"], body["cols"]), (40, 120))
        method, path, _, _ = self.server.requests[-1]
        self.assertEqual((method, path), ("DELETE", "/v1/sandboxes/s1/pty/pty-1"))

        _, path, _, body = self.server.requests[0]
        self.assertEqual(path, "/v1/sandboxes/s1")
        method, path, _, body = self.server.requests[1]
        self.assertEqual((method, path), ("POST", "/v1/sandboxes/s1/pty"))
        self.assertEqual(body, {"command": ["/bin/sh"], "rows": 30, "cols": 100})

    def test_pty_wait(self):
        pty = Sandbox.from_id(self.client, "s1").pty(["/bin/sh"])
        # The fake server always returns the same open chunk, so wait() needs a
        # closed response; patch the client read for this test.
        from orosbox.models import PtyResult

        results = iter([
            PtyResult(data=b"a", closed=False),
            PtyResult(data=b"b", closed=True, exit_code=3),
        ])
        pty.client.pty_read = lambda *args, **kwargs: next(results)  # type: ignore[method-assign]
        result = pty.wait(timeout_ms=100)
        self.assertEqual(result.data, b"ab")
        self.assertTrue(result.closed)
        self.assertEqual(result.exit_code, 3)
        pty.close()

    def test_list_sandboxes(self):
        sandboxes = self.client.list_sandboxes()
        self.assertEqual(len(sandboxes), 2)
        self.assertEqual(sandboxes[0].id, "s2")
        self.assertEqual(sandboxes[1].id, "s1")
        self.assertEqual(sandboxes[1].status, "exited")
        self.assertEqual(sandboxes[1].exit_code, 7)
        self.assertIsNotNone(sandboxes[1].expires_at)
        self.assertEqual(Sandbox.list(self.client)[0].id, "s2")

    def test_create_with_ttl(self):
        info = self.client.create_sandbox(template_id="alpine", ttl_seconds=30)
        self.assertEqual(info.id, "s1")
        _, _, _, body = self.server.requests[0]
        self.assertEqual(body["ttl_seconds"], 30)

    def test_delete(self):
        self.client.delete_sandbox("s1")
        method, path, _, _ = self.server.requests[0]
        self.assertEqual((method, path), ("DELETE", "/v1/sandboxes/s1"))

    def test_list_nodes(self):
        nodes = self.client.list_nodes()
        self.assertEqual(len(nodes), 1)
        self.assertEqual(nodes[0].id, "n1")
        self.assertEqual(nodes[0].sandbox_ids, ("s1",))

    def test_error_mapping(self):
        with self.assertRaises(AuthError):
            self.client._request("GET", "/v1/error/auth")
        with self.assertRaises(NotFoundError):
            self.client._request("GET", "/v1/error/notfound")
        with self.assertRaises(QuotaExceededError):
            self.client._request("POST", "/v1/error/quota")
        with self.assertRaises(APIError):
            self.client._request("GET", "/v1/error/server")

    def test_sandbox_context_manager(self):
        with Sandbox.create(self.client, template_id="alpine") as sbx:
            self.assertEqual(sbx.id, "s1")
            self.assertEqual(sbx.exec("echo hi").stdout, "hi\n")
        methods = [(method, path) for method, path, _, _ in self.server.requests]
        self.assertIn(("DELETE", "/v1/sandboxes/s1"), methods)

    def test_sandbox_from_id(self):
        sbx = Sandbox.from_id(self.client, "s1")
        self.assertEqual(sbx.info.node_id, "n1")


if __name__ == "__main__":
    unittest.main()
