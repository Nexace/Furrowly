#!/usr/bin/env python3
"""Minimal loopback HTTP fixture server for verify-furrowly.

Serves deterministic HTML with a unique marker phrase so fetch/index/search/
API/MCP checks never depend on the public internet.

Prints `PORT=<port>` to stdout once bound and flushed. Stop with SIGTERM/SIGINT.
"""

from __future__ import annotations

import http.server
import os
import signal
import sys

MARKER = os.environ.get(
    "VERIFY_MARKER",
    "furrowly-verify-quillback-9482",
)

PAGE_HTML = f"""<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Furrowly Verification Fixture</title>
  <meta name="description" content="Deterministic fixture page for end-to-end verification.">
</head>
<body>
  <main>
    <h1>Furrowly Verification Fixture</h1>
    <p>This local fixture page verifies fetch, indexing, search, HTTP API, and MCP stdio tools.</p>
    <p>Unique marker phrase: <strong>{MARKER}</strong>.</p>
    <p>Additional body text ensures readability extraction treats this as a substantive article page.</p>
  </main>
</body>
</html>
""".encode("utf-8")

ROBOTS_TXT = b"User-agent: *\nAllow: /\n"


class FixtureHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self) -> None:  # noqa: N802
        if self.path == "/robots.txt":
            self._send(200, "text/plain; charset=utf-8", ROBOTS_TXT)
        elif self.path in ("/", "/fixture.html"):
            self._send(200, "text/html; charset=utf-8", PAGE_HTML)
        elif self.path == "/health":
            self._send(200, "application/json", b'{"ok":true}\n')
        else:
            self._send(404, "text/plain; charset=utf-8", b"not found\n")

    def _send(self, code: int, content_type: str, body: bytes) -> None:
        self.send_response(code)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:  # noqa: A002
        sys.stderr.write(f"[fixture] {self.address_string()} - {format % args}\n")
        sys.stderr.flush()


def main() -> None:
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 0
    server = http.server.ThreadingHTTPServer(("127.0.0.1", port), FixtureHandler)

    def _stop(_signum: int, _frame: object) -> None:
        sys.exit(0)

    signal.signal(signal.SIGTERM, _stop)
    signal.signal(signal.SIGINT, _stop)

    bound_port = server.server_address[1]
    print(f"PORT={bound_port}", flush=True)
    try:
        server.serve_forever()
    except (KeyboardInterrupt, SystemExit):
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
