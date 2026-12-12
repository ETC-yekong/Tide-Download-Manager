#!/usr/bin/env python3
"""Dev-only test server: HTTP range requests with optional per-connection throttle.

Used by `scripts/smoke.sh` and manual poking. Not shipped with Tide.

    python3 scripts/range_server.py --port 8731 --size 32 --rate-mbps 8
"""

import argparse
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BLOCK = bytes(range(256)) * 16  # 4 KiB with every byte value


def payload(size: int) -> bytes:
    return (BLOCK * (size // len(BLOCK) + 1))[:size]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "TideTestServer/1.0"

    def log_message(self, fmt, *args):  # keep the console quiet
        pass

    def _rate(self) -> float:
        return self.server.rate_bytes  # type: ignore[attr-defined]

    def do_HEAD(self):
        body = self.server.body  # type: ignore[attr-defined]
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Type", "application/octet-stream")
        self.end_headers()

    def do_GET(self):
        body = self.server.body  # type: ignore[attr-defined]
        total = len(body)
        start, end = 0, total - 1
        partial = False

        header = self.headers.get("Range")
        if header and header.startswith("bytes="):
            spec = header[len("bytes="):].strip()
            first, _, last = spec.partition("-")
            try:
                start = int(first) if first else 0
                end = int(last) if last else total - 1
            except ValueError:
                self.send_error(400, "bad range")
                return
            end = min(end, total - 1)
            if start >= total or start > end:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{total}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            partial = True

        chunk = body[start:end + 1]
        self.send_response(206 if partial else 200)
        self.send_header("Content-Length", str(len(chunk)))
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header(
            "Content-Disposition", 'attachment; filename="test file.bin"'
        )
        self.send_header("Accept-Ranges", "bytes")
        if partial:
            self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
        self.send_header("Connection", "close")
        self.end_headers()

        rate = self._rate()
        sent = 0
        step = 64 * 1024
        began = time.monotonic()
        try:
            for offset in range(0, len(chunk), step):
                piece = chunk[offset:offset + step]
                self.wfile.write(piece)
                sent += len(piece)
                if rate:
                    target = sent / rate
                    delay = target - (time.monotonic() - began)
                    if delay > 0:
                        time.sleep(delay)
        except (BrokenPipeError, ConnectionResetError):
            pass  # the client closed early (probe, pause, cancel)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=8731)
    parser.add_argument("--size", type=float, default=32.0, help="MiB")
    parser.add_argument("--rate-mbps", type=float, default=0.0, help="per-connection MiB/s, 0 = unlimited")
    args = parser.parse_args()

    size = int(args.size * 1024 * 1024)
    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    server.body = payload(size)  # type: ignore[attr-defined]
    server.rate_bytes = int(args.rate_mbps * 1024 * 1024)  # type: ignore[attr-defined]
    server.daemon_threads = True
    print(f"serving {size} bytes on http://127.0.0.1:{args.port}/file.bin", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
