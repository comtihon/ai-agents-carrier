"""Records what the Python runtimes send to Docker, helm and Kubernetes.

    PYTHONPATH=. python <this file> > <hosts.json>

Run in a checkout of `v1.2.300`, the last state of the Python app.
The clients are the real ones, talking to a server that notes every request;
`helm` is not run, only its command line is noted. The unit tests of
`runtimes/docker.rs` and `runtimes/k8s.rs` compare the Rust hosts with this.
"""
import asyncio
import json
import os
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest import mock
from urllib.parse import parse_qsl, urlsplit

import httpx

SEEN: list[dict] = []
RUN = "0123456789abcdef"
CARRIER = "http://127.0.0.1:8000"


class Fake(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def handle_any(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        parts = urlsplit(self.path)
        path = parts.path
        if path.startswith("/v1.") and path.count("/") > 1:
            path = "/" + path.split("/", 2)[2]
        SEEN.append({
            "method": self.command,
            "path": path,
            "query": {k: json.loads(v) if v[:1] in "{[" else v for k, v in parse_qsl(parts.query)},
            "body": json.loads(body) if body else None,
        })
        answer, status = {}, 200
        if path.endswith("/containers/create"):
            answer, status = {"Id": "c1", "Warnings": []}, 201
        elif path.endswith("/containers/c1/json"):
            port = {"8000/tcp": [{"HostIp": "0.0.0.0", "HostPort": "1"}]}
            answer = {"Id": "c1", "State": {"Status": "running"}, "NetworkSettings": {"Ports": port}}
        elif path.endswith("/version"):
            answer = {"ApiVersion": "1.44"}
        elif path.endswith("/containers/json"):
            answer = [{"Id": "c1"}]
        elif path.endswith("/pods"):
            answer = {"kind": "PodList", "items": []}
        elif path.endswith("/secrets"):
            answer = {"kind": "SecretList", "items": [{"metadata": {"name": "lock"}}]}
        data = json.dumps(answer).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST = do_DELETE = handle_any


def took() -> list[dict]:
    seen = [request for request in SEEN if request["path"] != "/version"]
    SEEN.clear()
    return seen


async def healthy(_self, url, **_):
    return httpx.Response(200, request=httpx.Request("GET", url))


def agent(**fields):
    from app.domain.models.agent_definition import AgentDefinition

    return AgentDefinition(id="coder", name="Coder", **fields)


async def docker(url: str) -> list[dict]:
    os.environ["DOCKER_HOST"] = url.replace("http", "tcp")
    from app.runtime.docker import DockerRuntime

    cases = []
    for name, image, env in [
        ("plain", "ghcr.io/acme/agent:v1", {}),
        ("environment", "ghcr.io/acme/agent@sha256:" + "a" * 64, {"A": "x=1,y", "RUN_ID": "forged"}),
        ("no tag", "localhost:5000/agent", {}),
    ]:
        runtime = DockerRuntime()
        await runtime.spawn(agent(image=image), {}, RUN, CARRIER, env)
        started = took()
        await runtime.terminate_by_run_id(None, RUN)
        cases.append({"name": name, "image": image, "env": env, "start": started, "cleanup": took()})
        await runtime._client.close()
    return cases


class Helm:
    returncode = 0

    def __init__(self, stderr: bytes = b""):
        self.stderr = stderr
        self.returncode = 1 if stderr else 0

    async def communicate(self, *_):
        return b"", self.stderr


async def k8s(url: str) -> list[dict]:
    from kubernetes import client, config

    from app.core import config as settings
    from app.runtime.k8s import K8sRuntime

    def connect():
        # Newer clients refuse the type the Python code gives a claim.
        client.V1ResourceRequirements = client.V1VolumeResourceRequirements
        c = client.Configuration()
        c.host = url
        client.Configuration.set_default(c)

    chart = "oci://ghcr.io/acme/charts/agent"
    values = {
        "image.tag": "v1.2", "replicaCount": 2, "debug": True, "resources.limits.memory": "1Gi",
        "serviceAccount.name": "admin", "nested": {"a": 1},
    }
    cases = []
    for name, helm_values, env, account, identity, volume in [
        ("plain", {}, {}, None, False, None),
        ("values", values, {"TOKEN": "abc"}, "runner", True, None),
        ("volume", {}, {}, None, False, {"pvc_mount_point": "/data", "pvc_name": "cache"}),
        ("comma in a variable", {}, {"X": "a,serviceAccount.name=admin"}, None, False, None),
        ("comma in a value", {"image.tag": "v1,serviceAccount.name=admin"}, {}, None, False, None),
    ]:
        commands: list[list[str]] = []

        async def execute(*argv, **_):
            commands.append(list(argv[1:]))
            return Helm()

        chosen = settings.Settings(AGENT_IDENTITY_POD_TOKENS=identity)
        with (
            mock.patch.object(settings, "get_settings", lambda: chosen),
            mock.patch.object(asyncio, "create_subprocess_exec", execute),
            mock.patch.object(config, "load_incluster_config", connect),
        ):
            runtime = K8sRuntime("agents", CARRIER, account)
            definition = agent(helm_chart=chart, helm_values=helm_values)
            await runtime.spawn(definition, volume or {}, RUN, "http://public", env)
            started, calls = commands[:], took()
            commands.clear()
            await runtime.uninstall_release("rel")
        cases.append({
            "name": name, "helm_chart": chart, "helm_values": helm_values, "env": env, "service_account": account,
            "identity": identity, "volume": volume, "helm": started, "kubernetes": calls, "uninstall": commands[0],
        })

    # Clearing a lock, looking at a pod, deleting a claim.
    async def refuse(*_, **__):
        return Helm(b"no revision")

    from app.runtime.pvc_manager import PvcManager

    with (
        mock.patch.object(asyncio, "create_subprocess_exec", refuse),
        mock.patch.object(config, "load_incluster_config", connect),
    ):
        runtime = K8sRuntime("agents", CARRIER)
        await runtime._unlock_helm_release("rel")
        unlock = took()
        await runtime._get_pod_status("rel")
        pod = took()
        await PvcManager("agents").delete_pvc("cache")
    return {"starts": cases, "unlock": unlock, "pod_status": pod, "delete_claim": took()}


async def main():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Fake)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}"
    with mock.patch.object(httpx.AsyncClient, "get", healthy):
        recorded = {"run_id": RUN, "docker": await docker(url), "kubernetes": await k8s(url)}
    server.shutdown()
    json.dump(recorded, sys.stdout, indent=1, sort_keys=True)
    print()


if __name__ == "__main__":
    asyncio.run(main())
