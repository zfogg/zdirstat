"""Check existing-only CLI behavior before a configured root has a commit."""

import http.server
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import threading


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-unready-") as temporary:
        root = pathlib.Path(temporary).resolve()
        path = (
            "utf16le:" + str(root).encode("utf-16-le").hex()
            if os.name == "nt"
            else "unix:" + os.fsencode(root).hex()
        )
        posts = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                if self.path == "/v2/mft/roots":
                    body = []
                elif self.path == "/v1/status":
                    body = {
                        "pid": 1,
                        "watermark": 0,
                        "roots": [
                            {
                                "root": path,
                                "configured": True,
                                "revision": 0,
                                "reference_at": None,
                            }
                        ],
                        "progress": [],
                    }
                else:
                    self.send_error(404)
                    return
                data = json.dumps(body).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_POST(self):
                posts.append(self.path)
                self.send_error(500)

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            endpoint = f"http://127.0.0.1:{server.server_port}"
            result = subprocess.run(
                [str(binary), "--indexed", "--server", endpoint, str(root)],
                capture_output=True,
                text=True,
                encoding="utf-8",
                timeout=5,
            )
            if (
                result.returncode == 0
                or "no committed index exists yet" not in result.stderr
            ):
                raise RuntimeError(
                    f"missing unready-index diagnostic: {result.stdout}\n{result.stderr}"
                )
            if posts:
                raise RuntimeError(
                    f"existing-only client unexpectedly made write requests: {posts}"
                )
            print(
                "PASS: an unready existing index fails promptly without requesting a refresh"
            )
        finally:
            server.shutdown()
            server.server_close()
            worker.join()


if __name__ == "__main__":
    main()
