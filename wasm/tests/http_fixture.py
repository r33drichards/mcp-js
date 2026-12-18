"""Loopback HTTP origin for the fetch and remote module integration tests."""

from contextlib import contextmanager, suppress
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def _reply(self, status, body=b"", mime="text/plain", headers=None):
        self.send_response(status)
        if status != 204:
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(body)))
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        if self.command != "HEAD" and body:
            # A client enforcing a size limit may close before reading /large.
            with suppress(BrokenPipeError, ConnectionResetError):
                self.wfile.write(body)

    def do_GET(self):
        path = self.path.partition("?")[0]
        if path == "/json":
            self._reply(200, b'{"answer":42}', "application/json", {"X-Fixture": "yes"})
        elif path == "/bytes":
            self._reply(200, bytes([0, 1, 127, 128, 255]), "application/octet-stream")
        elif path == "/chunked":
            self.send_response(200)
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            self.wfile.write(b"3\r\nhel\r\n2\r\nlo\r\n0\r\n\r\n")
        elif path == "/empty":
            self._reply(204)
        elif path == "/redirect":
            self._reply(302, headers={"Location": "/json"})
        elif path == "/large":
            self._reply(200, b"x" * (1024 * 1024 + 1))
        elif path == "/module.js":
            script = b'import { n } from "./nested.js"; export default n * 2;'
            self._reply(200, script, "text/javascript")
        elif path == "/nested.js":
            self._reply(200, b"export const n = 21;", "text/javascript")
        elif path == "/lib/asset.js":
            script = b'export const url = import.meta.url; export default new URL("../json", url);'
            self._reply(200, script, "text/javascript")
        elif path == "/module.ts":
            self._reply(200, b"const n: number = 42; export default n;", "application/typescript")
        elif path == "/invalid.js":
            self._reply(200, b"export const = ;", "text/javascript")
        else:
            self._reply(404, b"not found")

    do_HEAD = do_GET

    def do_POST(self):
        if self.path.partition("?")[0] != "/echo":
            self._reply(404, b"not found")
            return
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        self._reply(
            200,
            body,
            self.headers.get("Content-Type", "application/octet-stream"),
            {"X-Method": self.command, "X-Echo": self.headers.get("X-Echo", "")},
        )

    do_PUT = do_POST


@contextmanager
def fixture(tls=None):
    """Yield a new origin with an OS-assigned port and stop it on exit."""
    with ThreadingHTTPServer(("127.0.0.1", 0), _Handler) as server:
        if tls is not None:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
        thread = Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        try:
            scheme = "https" if tls else "http"
            yield f"{scheme}://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()
