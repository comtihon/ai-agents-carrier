"""An agent server without a model, for scripts/ci/runtime_smoke.py.

Speaks the HTTP protocol of pi-cloud-agent (`/health`, `/start`, `/poll`,
`/terminate`) and answers a task with its own name and whether it could reach
carrier back. Standard library only: it runs in a plain python image.
"""

import json
import os
import threading
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

OUTPUTS: list[dict] = []
STATUS = {"status": "idle"}


def work() -> None:
    """Report whether the callback address given by the runtime answers."""
    url = os.environ["BACKEND_CALLBACK_URL"].rstrip("/") + "/health"
    try:
        with urllib.request.urlopen(url, timeout=10) as answer:
            reached = f"HTTP {answer.status}"
    except OSError as exc:
        reached = f"unreachable: {exc}"
    OUTPUTS.append({"type": "final", "content": {"result": f"fake-agent callback={reached}"}})
    STATUS["status"] = "finished"


class Handler(BaseHTTPRequestHandler):
    def answer(self, body: dict, status: int = 200) -> None:
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self) -> None:
        if self.path == "/health":
            self.answer({"status": "ok"})
        elif self.path == "/poll":
            # Each output is delivered once. The status is read first: a task
            # that finishes in between is then reported by the next poll.
            status = STATUS["status"]
            outputs = [OUTPUTS.pop(0) for _ in range(len(OUTPUTS))]
            self.answer({"status": status, "outputs": outputs})
        else:
            self.answer({"detail": "Not Found"}, 404)

    def do_POST(self) -> None:
        self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if self.path == "/start":
            STATUS["status"] = "working"
            threading.Thread(target=work, daemon=True).start()
            self.answer({"status": "started"}, 202)
        elif self.path == "/terminate":
            self.answer({"status": "terminating"})
            threading.Thread(target=self.server.shutdown, daemon=True).start()
        else:
            self.answer({"detail": "Not Found"}, 404)


if __name__ == "__main__":
    ThreadingHTTPServer(("0.0.0.0", int(os.environ.get("AGENT_PORT", "8000"))), Handler).serve_forever()
