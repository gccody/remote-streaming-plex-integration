#!/usr/bin/env python3
"""Static file server with HTTP Range support and directory listings.

python3's built-in http.server ignores Range headers, which this project
needs. Use this to serve local test videos:

    python3 scripts/dev-server.py ./media 8000 [bind-address]
"""
import os
import re
import sys
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer


class RangeHandler(SimpleHTTPRequestHandler):
    def send_head(self):
        path = self.translate_path(self.path)
        rng = self.headers.get("Range")
        if os.path.isdir(path) or not rng or not os.path.isfile(path):
            return super().send_head()
        m = re.fullmatch(r"bytes=(\d*)-(\d*)", rng.strip())
        size = os.path.getsize(path)
        if not m or (not m[1] and not m[2]):
            self.send_error(416)
            return None
        if m[1]:
            start, end = int(m[1]), int(m[2]) if m[2] else size - 1
        else:  # suffix range: last N bytes
            start, end = max(0, size - int(m[2])), size - 1
        end = min(end, size - 1)
        if start > end:
            self.send_response(416)
            self.send_header("Content-Range", f"bytes */{size}")
            self.end_headers()
            return None
        f = open(path, "rb")
        f.seek(start)
        self.send_response(206)
        self.send_header("Content-Type", self.guess_type(path))
        self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        self.send_header("Content-Length", str(end - start + 1))
        self.send_header("Accept-Ranges", "bytes")
        self.end_headers()
        self._remaining = end - start + 1
        return f

    def copyfile(self, source, outputfile):
        remaining = getattr(self, "_remaining", None)
        if remaining is None:
            return super().copyfile(source, outputfile)
        while remaining > 0:
            buf = source.read(min(remaining, 256 * 1024))
            if not buf:
                break
            outputfile.write(buf)
            remaining -= len(buf)


if __name__ == "__main__":
    root = sys.argv[1] if len(sys.argv) > 1 else "."
    port = int(sys.argv[2]) if len(sys.argv) > 2 else 8000
    bind = sys.argv[3] if len(sys.argv) > 3 else "127.0.0.1"
    handler = partial(RangeHandler, directory=root)
    print(f"serving {os.path.abspath(root)} on http://{bind}:{port}/", flush=True)
    ThreadingHTTPServer((bind, port), handler).serve_forever()
