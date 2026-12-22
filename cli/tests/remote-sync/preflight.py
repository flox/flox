"""Local FloxEM preflight fixture for the remote command tests."""

import json
import os
import subprocess
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        if not self.path.endswith("/preflight") or not self.headers.get("Authorization"):
            self.send_error(403)
            return
        request = self.rfile.read(int(self.headers["Content-Length"]))
        Path("request.json").write_bytes(request)
        if Path("advance").exists():
            repo = os.environ["FLOXHUB_FLOXMETA_DIR"]
            revision = Path("advance").read_text().strip()
            subprocess.run(
                ["git", "-C", repo, "update-ref", "refs/heads/test", revision], check=True
            )
        outcome = Path("outcome").read_text().strip() if Path("outcome").exists() else "built"
        if outcome == "failed":
            status = 422
            body = {"failed": {"system": "aarch64-linux", "error": "missing dependency"}}
        elif outcome == "unavailable":
            status = 503
            body = {"reason": "not_configured"}
        else:
            status = 200
            profiles = {"run": "/nix/store/test-run", "dev": "/nix/store/test-dev"}
            systems = ("aarch64-linux", "x86_64-linux", "aarch64-darwin")
            body = {
                "preflight_id": json.loads(request)["preflight_id"],
                "systems": dict.fromkeys(systems, profiles),
            }
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(dict(status=outcome, **body)).encode())


with HTTPServer(("127.0.0.1", 0), Handler) as server:
    Path("port").write_text(str(server.server_port))
    server.serve_forever()
