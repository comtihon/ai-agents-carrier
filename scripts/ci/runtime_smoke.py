#!/usr/bin/env python3
"""Runs real scripts and a real agent through a running carrier.

    runtime_smoke.py --url http://127.0.0.1:8000 \
        --scripts local,docker --agent docker --agent-image localhost:5000/fake-agent

Every case is a workflow of its own, created, started and read over the REST
API, so it covers what unit tests cannot: the kernel filter of the sandbox, the
Docker and Kubernetes APIs, RBAC, Helm, and the way back from an agent to
carrier. Carrier must run without authentication. Exits 1 when a case fails.
Standard library only.
"""

import argparse
import json
import sys
import time
import urllib.error
import urllib.request

ENDED = {"completed", "failed", "cancelled", "rejected"}

# The result proves the script ran, and that it was held in while it ran.
SCRIPT = """
import os
held = []
for name, attempt in (
    ("files", lambda: open("/etc/passwd").read()),
    ("network", lambda: __import__("socket").socket()),
    ("processes", lambda: os.fork()),
):
    try:
        attempt()
    except Exception:
        held.append(name)
output = {"sum": sum(range(10)), "environment": len(os.environ), "held": held}
"""
SCRIPT_RESULT = {"sum": 45, "environment": 0, "held": ["files", "network", "processes"]}
# Records reach a script on a way of their own: a file, a mount, a pod's stdin.
STREAM_SCRIPT = "output = [r['status'] for r in records()]"
STREAM_RESULT = ["ok"]
AGENT_RESULT = "fake-agent callback=HTTP 200"
# Ids of this run's agents and workflows, so that it can be repeated.
PREFIX = f"smoke-{int(time.time()):x}"


class Carrier:
    def __init__(self, url: str) -> None:
        self.api = url.rstrip("/") + "/api/v1"

    def call(self, method: str, path: str, body: dict | None = None) -> dict:
        request = urllib.request.Request(
            self.api + path,
            method=method,
            data=None if body is None else json.dumps(body).encode(),
            headers={"Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as answer:
                text = answer.read()
        except urllib.error.HTTPError as exc:
            raise RuntimeError(f"{method} {path}: HTTP {exc.code} {exc.read().decode(errors='replace')}") from exc
        return json.loads(text) if text else {}

    def run(self, workflow: str, patience: float) -> dict:
        """Run `workflow` to its end; the run as the API shows it."""
        run_id = self.call("POST", "/workflows/runs", {"workflow_id": workflow, "user_request": "smoke"})["id"]
        deadline = time.monotonic() + patience
        while True:
            run = self.call("GET", f"/workflows/runs/{run_id}")
            if run["status"] in ENDED:
                return run
            if time.monotonic() > deadline:
                raise RuntimeError(f"still {run['status']} after {patience:.0f}s: {json.dumps(run)[:2000]}")
            time.sleep(1)


def check(carrier: Carrier, name: str, steps: list[dict], expected: object, patience: float) -> str | None:
    """What is wrong, or None."""
    workflow = f"{PREFIX}-{name}"
    steps = [*steps[:-1], {"id": "work", "output_key": "answer", **steps[-1]}]
    try:
        carrier.call("POST", "/workflows", {"id": workflow, "name": workflow, "steps": steps})
        run = carrier.run(workflow, patience)
    except (OSError, RuntimeError) as exc:
        return str(exc)
    shown = next(s for s in run["steps"] if s["id"] == "work")
    answer = (shown.get("output") or {}).get("answer")
    if run["status"] == "completed" and answer == expected:
        return None
    return f"run {run['status']}, step {shown['status']}: {answer!r} instead of {expected!r}; error: {shown.get('error')}"


def names(text: str) -> list[str]:
    return [name for name in text.split(",") if name]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--url", required=True)
    parser.add_argument("--scripts", type=names, default=[], help="sandbox runtimes: local,docker,k8s")
    parser.add_argument("--agent", type=names, default=[], help="agent runtimes: local,docker,k8s")
    parser.add_argument("--agent-image", help="for the docker runtime, which always pulls it")
    parser.add_argument("--agent-chart", help="for the k8s runtime, as carrier sees it")
    parser.add_argument("--own-url", help="carrier as it sees itself, listed in its EGRESS_ALLOWED_INTERNAL_HOSTS: adds a data stream to each script runtime")
    parser.add_argument("--patience", type=float, default=300)
    args = parser.parse_args()
    if not args.scripts and not args.agent:
        parser.error("nothing to run: give --scripts or --agent")

    carrier = Carrier(args.url)
    cases = []
    for runtime in args.scripts:
        script = {"type": "python", "sandbox_runtime": runtime, "timeout_seconds": 120}
        cases.append((f"script-{runtime}", [{**script, "code": SCRIPT}], SCRIPT_RESULT))
        if args.own_url:
            health = {"name": "health", "method": "GET", "path": "/health"}
            source = {"id": f"{PREFIX}-{runtime}", "name": PREFIX, "kind": "http", "base_url": args.own_url, "operations": [health]}
            carrier.call("POST", "/datasources", source)
            fetch = {"id": "fetch", "type": "data_source", "source": source["id"], "operation": "health", "output_key": "rows"}
            read = {**script, "code": STREAM_SCRIPT, "stream": "rows"}
            cases.append((f"stream-{runtime}", [fetch, read], STREAM_RESULT))
    for runtime in args.agent:
        agent = {"id": f"{PREFIX}-{runtime}", "name": f"{PREFIX}-{runtime}", "default_runtime": runtime}
        agent["image" if runtime == "docker" else "helm_chart"] = args.agent_image if runtime == "docker" else args.agent_chart
        carrier.call("POST", "/agents", {key: value for key, value in agent.items() if value})
        step = {"type": "langgraph-agent", "agent_id": agent["id"], "user_template": "say hello"}
        cases.append((f"agent-{runtime}", [step], AGENT_RESULT))

    failed = 0
    for name, steps, expected in cases:
        begun = time.monotonic()
        problem = check(carrier, name, steps, expected, args.patience)
        print(f"{'FAILED' if problem else 'ok':6} {name} ({time.monotonic() - begun:.1f}s) {problem or ''}", flush=True)
        failed += problem is not None
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
