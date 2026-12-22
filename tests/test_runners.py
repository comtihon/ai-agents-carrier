"""Runners: number-matching enrollment, runner sockets, and runner agent steps
(including parking on a usage limit and resuming the same session)."""

from __future__ import annotations

import asyncio
import json
from datetime import datetime, timedelta, timezone
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, MagicMock

import httpx
import pytest
import uvicorn
import websockets
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage

import app.steps.acp_executor as acp_executor
import app.steps.acp_runner_workspace as acp_runner_workspace
from app.api.app import create_app
from app.application.runner_workspaces import recorded_workspaces, remove_run_workspaces
from app.application.runners import get_runner_hub, sha256
from app.core.config import Settings
from app.core.container import ApplicationContainer
from app.domain.models.agent_definition import AgentDefinition
from app.domain.models.runner import Runner
from app.infrastructure.auth.authorization import Subject, reset_current_subject, set_current_subject
from app.infrastructure.config.graph_loader import YamlGraphRegistry
from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.infrastructure.persistence.agent_backend import AgentDefinitionBackend
from app.infrastructure.persistence.mongo import MongoGraphRunRepository
from app.infrastructure.persistence.runner_backend import InMemoryRunnerBackend
from app.infrastructure.tools.mcp_client import McpToolsProvider
from app.steps.acp_executor import CONTINUE_PROMPT, quota_checkpoint_key, run_acp_agent, usable_checkpoint


class MemoryAgents(AgentDefinitionBackend):
    def __init__(self) -> None:
        self.docs: dict[str, AgentDefinition] = {}

    async def list(self):
        return list(self.docs.values())

    async def get(self, agent_id):
        return self.docs.get(agent_id)

    async def create(self, definition):
        definition.touch()
        self.docs[definition.id] = definition
        return definition

    async def update(self, agent_id, definition):
        definition.touch()
        self.docs[agent_id] = definition
        return definition

    async def delete(self, agent_id):
        self.docs.pop(agent_id, None)


def _with_test_subject(app):
    """Bind the subject named by X-Test-User, as OAuthMiddleware would."""

    async def wrapped(scope, receive, send):
        user = dict(scope.get("headers") or ()).get(b"x-test-user") if scope["type"] == "http" else None
        if not user:
            return await app(scope, receive, send)
        name = user.decode()
        token = set_current_subject(Subject(id=name, name=name.title(), is_super_admin=name == "admin"))
        try:
            return await app(scope, receive, send)
        finally:
            reset_current_subject(token)

    return wrapped


class Server:
    def __init__(self) -> None:
        self.runners = InMemoryRunnerBackend()
        self.agents = MemoryAgents()
        self.port = 0

    @property
    def http(self) -> str:
        return f"http://127.0.0.1:{self.port}/api/v1/acp/runners"

    @property
    def ws(self) -> str:
        return f"ws://127.0.0.1:{self.port}/api/v1/acp/runners/connect"

    def client(self, user: str | None = None) -> httpx.AsyncClient:
        return httpx.AsyncClient(base_url=self.http, headers={"x-test-user": user} if user else {}, timeout=10)


@pytest.fixture
async def server():
    s = Server()
    mcp = MagicMock(spec=McpToolsProvider)
    mongo_provider = MagicMock()
    mongo_provider.close = AsyncMock()
    container = ApplicationContainer(
        settings=Settings(),
        llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=mcp,
        yaml_graph_registry=YamlGraphRegistry({}),
        mongo_provider=mongo_provider,
        run_repository=AsyncMock(spec=MongoGraphRunRepository),
        openhands=MagicMock(spec=OpenHandsAdapter),
        agent_backend=s.agents,
        runner_backend=s.runners,
    )
    app = create_app()
    app.state.container = container
    hub = get_runner_hub()
    hub.backend = s.runners
    hub.sessions.clear()
    config = uvicorn.Config(
        _with_test_subject(app), host="127.0.0.1", port=0, log_level="warning", lifespan="off", ws="websockets-sansio"
    )
    srv = uvicorn.Server(config)
    task = asyncio.create_task(srv.serve())
    while not srv.started:
        await asyncio.sleep(0.01)
    s.port = srv.servers[0].sockets[0].getsockname()[1]
    yield s
    srv.should_exit = True
    await task
    hub.sessions.clear()


# ─── enrollment ──────────────────────────────────────────────────────────────


async def _enroll(s: Server) -> dict:
    async with s.client() as c:
        r = await c.post("/enrollments", json={
            "hostname": "val-laptop", "os": "linux", "arch": "x64", "tz": "Europe/Berlin", "version": "0.2.0",
            "agents": ["claude", "codex", "bad name!"], "default_agent": "claude",
        })
    assert r.status_code == 201, r.text
    return r.json()


async def test_enrollment_by_number(server):
    e = await _enroll(server)
    assert len(e["code"]) == 6 and e["code"].isdigit()
    poll_headers = {"Authorization": f"Bearer {e['poll_token']}"}
    async with server.client() as anon, server.client("alice") as alice, server.client("bob") as bob:
        assert (await anon.get(f"/enrollments/{e['enrollment_id']}/poll", headers=poll_headers)).json() == {"status": "pending"}
        assert (await anon.get(f"/enrollments/{e['enrollment_id']}/poll")).status_code == 404

        wrong = "000000" if e["code"] != "000000" else "111111"
        assert (await alice.post("/enrollments/lookup", json={"code": wrong})).status_code == 404
        shown = f"{e['code'][:3]} {e['code'][3:]}"
        found = (await alice.post("/enrollments/lookup", json={"code": shown})).json()
        assert found["hostname"] == "val-laptop"
        assert found["agents"] == ["claude", "codex"]
        assert found["request_ip"] == "127.0.0.1"

        assert (await alice.post(f"/enrollments/{e['enrollment_id']}/approve", json={"code": wrong})).status_code == 404
        r = await alice.post(f"/enrollments/{e['enrollment_id']}/approve", json={"code": e["code"], "name": "Alice laptop", "agents": ["claude"]})
        assert r.status_code == 200, r.text
        body = r.json()
        runner = body["runner"]
        assert runner["name"] == "Alice laptop" and runner["owner_id"] == "alice" and runner["visibility"] == "private"
        assert "secret_hash" not in runner
        assert [a["acp_agent"] for a in body["agents"]] == ["claude"]
        agent = body["agents"][0]
        assert agent["default_runtime"] == "runner" and agent["runner_id"] == runner["id"] and agent["protocol"] == "acp"
        assert agent["owner_id"] == "alice" and agent["visibility"] == "private"

        # A decided enrollment cannot be approved again.
        assert (await bob.post(f"/enrollments/{e['enrollment_id']}/approve", json={"code": e["code"]})).status_code == 404

        approved = (await anon.get(f"/enrollments/{e['enrollment_id']}/poll", headers=poll_headers)).json()
        assert approved["status"] == "approved" and approved["runner_id"] == runner["id"]
        assert approved["token"].startswith(runner["id"] + ".")
        assert (await anon.get(f"/enrollments/{e['enrollment_id']}/poll", headers=poll_headers)).status_code == 410

        assert [r["id"] for r in (await alice.get(server.http)).json()] == [runner["id"]]
        assert (await bob.get(server.http)).json() == []
        listed = (await alice.get(server.http)).json()[0]
        assert listed["online"] is False
        assert listed["agent_definitions"] == [{"id": agent["id"], "name": agent["name"], "acp_agent": "claude"}]

        # bob cannot point his own agent at alice's machine
        r = await bob.post("http://127.0.0.1:%d/api/v1/agents" % server.port, json={
            "id": "sneaky", "default_runtime": "runner", "runner_id": runner["id"], "acp_agent": "claude",
        })
        assert r.status_code == 400
        r = await alice.post(f"/{runner['id']}/agents", json={"acp_agent": "codex"})
        assert r.status_code == 201 and r.json()["acp_agent"] == "codex"
        assert (await bob.delete(f"/{runner['id']}")).status_code == 404


async def test_wrong_numbers_are_rate_limited(server):
    async with server.client("mallory") as c:
        e = await _enroll(server)
        wrong = [f"{i:06d}" for i in range(10) if f"{i:06d}" != e["code"]][:5]
        for code in wrong:
            assert (await c.post("/enrollments/lookup", json={"code": code})).status_code == 404
        r = await c.post("/enrollments/lookup", json={"code": e["code"]})
        assert r.status_code == 429


async def test_deny_and_expiry(server):
    e = await _enroll(server)
    async with server.client("alice") as alice, server.client() as anon:
        assert (await alice.post(f"/enrollments/{e['enrollment_id']}/deny", json={"code": e["code"]})).json() == {"status": "denied"}
        r = await anon.get(f"/enrollments/{e['enrollment_id']}/poll", headers={"Authorization": f"Bearer {e['poll_token']}"})
        assert r.json() == {"status": "denied"}
    e2 = await _enroll(server)
    server.runners.enrollments[e2["enrollment_id"]].expires_at = datetime.now(timezone.utc) - timedelta(seconds=1)
    async with server.client() as anon, server.client("alice") as alice:
        r = await anon.get(f"/enrollments/{e2['enrollment_id']}/poll", headers={"Authorization": f"Bearer {e2['poll_token']}"})
        assert r.json() == {"status": "expired"}
        assert (await alice.post("/enrollments/lookup", json={"code": e2["code"]})).status_code == 404


async def test_public_endpoints(server):
    async with server.client() as anon:
        info = (await anon.get("/info")).json()
        assert info["runners"] is True
        text = (await anon.get("/install.md")).text
        assert "acp-web-proxy install" in text


# ─── sockets ─────────────────────────────────────────────────────────────────


async def _runner(s: Server, owner: str = "alice", **over: Any) -> tuple[Runner, str]:
    r = Runner(
        id="rnr-1", name="laptop", hostname="val-laptop", os="linux", tz="UTC",
        agents=["claude", "codex"], default_agent="claude", secret_hash=sha256("sekret"),
        owner_id=owner, visibility="private", **over,
    )
    await s.runners.save_runner(r)
    return r, "rnr-1.sekret"


def _chunk(text: str) -> dict:
    return {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {
        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}}


class FakeRunner:
    """acp-web-proxy in dial mode with a scripted ACP agent behind it."""

    LIMIT_ERROR = {"code": -32603, "message": "Internal error", "data": {
        "message": "You've hit your usage limit. Try again at 3:42 PM.", "codex_error_info": "usage_limit_exceeded"}}

    def __init__(self, s: Server, token: str, prompts: list[Any]) -> None:
        self.s, self.token = s, token
        self.script = list(prompts)  # per session/prompt: "ok" | "limit"
        self.prompts: list[dict] = []
        self.calls: list[tuple[str, dict]] = []
        self.conns: dict[str, dict] = {}  # connection id → {"frames": [...], "ws": ...}
        self.control = None
        self.task: asyncio.Task | None = None
        self.forget_after_limit = False
        self.responses: dict[str, asyncio.Future] = {}  # our own requests to carrier (_carrier/ask)
        self.refuse_config_on_load = False
        self.load_session = True  # the agent's loadSession capability
        self.refuse_load = False  # session/load answers an error
        self.upload_result: dict = {"event": "uploaded", "bytes": 10}
        # Answer to _proxy/remove_workspace; None: an older proxy without the method.
        self.remove_result: dict | None = {"removed": True}
        self.removed: list[str] = []
        self.closed: list[str] = []  # connections carrier closed (_proxy/close)

    async def start(self) -> None:
        self.control = await websockets.connect(self.s.ws, additional_headers={"Authorization": f"Bearer {self.token}"})
        await self.control.send(json.dumps({"jsonrpc": "2.0", "id": "register", "method": "_proxy/register", "params": {
            "runner_id": "rnr-1", "agents": ["claude", "codex"], "default_agent": "claude", "version": "0.2.0",
            "os": "linux", "tz": "UTC", "workspace": "/home/val/carrier-workspaces"}}))
        assert json.loads(await self.control.recv())["result"]["runner_id"] == "rnr-1"
        self.task = asyncio.create_task(self._control_loop())

    async def stop(self) -> None:
        if self.task:
            self.task.cancel()
        for c in self.conns.values():
            if c.get("ws") is not None:
                await c["ws"].close()
        if self.control is not None:
            await self.control.close()

    async def _control_loop(self) -> None:
        async for raw in self.control:
            msg = json.loads(raw)
            if msg.get("method") == "_proxy/open":
                p = msg["params"]
                cid = p["connection_id"]
                if p.get("resume") and cid not in self.conns:
                    await self.control.send(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32602, "message": f"unknown connection {cid}"}}))
                    continue
                self.conns.setdefault(cid, {"frames": []})
                await self.control.send(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"connection_id": cid}}))
                asyncio.create_task(self._data(cid, int(p.get("last_seq") or 0)))
            elif msg.get("method") == "_proxy/close":
                # acp-web-proxy shuts the connection down and kills its agent.
                cid = msg["params"]["connection_id"]
                self.closed.append(cid)
                conn = self.conns.pop(cid, None)
                if conn is not None and conn.get("ws") is not None:
                    await conn["ws"].close()
                await self.control.send(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {}}))
            elif msg.get("method") == "_proxy/remove_workspace":
                if self.remove_result is None:
                    await self.control.send(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "error": {
                        "code": -32601, "message": "unknown method _proxy/remove_workspace"}}))
                    continue
                self.removed.append(msg["params"]["dir"])
                await self.control.send(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": self.remove_result}))

    async def _data(self, cid: str, last_seq: int) -> None:
        conn = self.conns[cid]
        ws = await websockets.connect(f"{self.s.ws}/connections/{cid}", additional_headers={"Authorization": f"Bearer {self.token}"})
        conn["ws"] = ws
        for frame in conn["frames"][last_seq:]:
            await ws.send(frame)
        try:
            async for raw in ws:
                await self._on_frame(cid, json.loads(raw))
        except websockets.ConnectionClosed:
            pass

    async def emit(self, cid: str, obj: dict) -> None:
        conn = self.conns.get(cid)
        if conn is None:
            return
        frame = json.dumps(obj)
        conn["frames"].append(frame)
        try:
            await conn["ws"].send(frame)
        except Exception:
            pass

    async def _on_frame(self, cid: str, msg: dict) -> None:
        m, rid, p = msg.get("method"), msg.get("id"), msg.get("params") or {}
        if m is None:
            fut = self.responses.get(str(rid))
            if fut is not None and not fut.done():
                fut.set_result(msg.get("result"))
            return
        self.calls.append((m, p))
        reply = lambda result: self.emit(cid, {"jsonrpc": "2.0", "id": rid, "result": result})  # noqa: E731
        if m == "_proxy/launch":
            ws = (p.get("config") or {}).get("workspace")
            self.conns[cid]["workspace"] = ws
            await reply({"connection_id": cid, "agent": p.get("agent"),
                         **({"workspace": {"dir": ws["dir"], "restore": "restored"}} if ws else {})})
        elif m == "initialize":
            await reply({"protocolVersion": 1, "agentCapabilities": {"loadSession": self.load_session, "mcpCapabilities": {"http": True}}})
        elif m == "session/new":
            await reply({"sessionId": "s1"})
        elif m == "session/load":
            if self.refuse_load:
                await self.emit(cid, {"jsonrpc": "2.0", "id": rid, "error": {"code": -32002, "message": "Resource not found"}})
                return
            await self.emit(cid, _chunk("HISTORY "))
            await reply({})
        elif m == "session/set_config_option":
            if self.refuse_config_on_load and any(c == "session/load" for c, _ in self.calls):
                await self.emit(cid, {"jsonrpc": "2.0", "id": rid, "error": {"code": -32602, "message": "Invalid params"}})
            else:
                await reply({"configOptions": []})
        elif m == "session/prompt":
            self.prompts.append(p)
            step = self.script.pop(0) if self.script else "ok"
            if step == "hang":
                return  # the agent works on, and on
            if step == "ask":
                # Ask carrier a question mid-turn, then finish once it answers
                # (in a task: this frame loop must keep reading the answer).
                async def ask_then_finish() -> None:
                    fut = asyncio.get_running_loop().create_future()
                    self.responses["ask-1"] = fut
                    await self.emit(cid, {"jsonrpc": "2.0", "id": "ask-1", "method": "_carrier/ask",
                                          "params": {"question": "which branch?"}})
                    self.answer = await fut
                    await self.emit(cid, _chunk('{"summary": "done"}'))
                    await reply({"stopReason": "end_turn"})

                asyncio.get_running_loop().create_task(ask_then_finish())
                return
            if step == "limit":
                await self.emit(cid, {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {
                    "sessionUpdate": "plan", "entries": [{"content": "port the shaders", "status": "in_progress"}]}}})
                await self.emit(cid, _chunk("half done. "))
                await self.emit(cid, {"jsonrpc": "2.0", "id": rid, "error": self.LIMIT_ERROR})
                if self.forget_after_limit:
                    # The proxy restarted: its connections are gone.
                    conn = self.conns.pop(cid)
                    await conn["ws"].close()
                return
            await self.emit(cid, _chunk('{"summary": "done"}'))
            if self.conns[cid].get("workspace"):
                await self.emit(cid, {"jsonrpc": "2.0", "method": "_proxy/workspace", "params": self.upload_result})
            await reply({"stopReason": "end_turn"})
        elif m == "_proxy/shutdown":
            await reply({})


class Runs:
    def __init__(self) -> None:
        self.run = SimpleNamespace(id="run-1", state={}, touch=lambda: None, runner_workspaces=[])
        self.history: list[dict] = []

    async def get(self, run_id):
        return self.run

    async def update(self, run):
        self.history.append(dict(run.state))

    async def add_runner_workspace(self, run_id, rec):
        self.run.runner_workspaces.append(rec)

    async def remove_runner_workspaces(self, run_id, pairs):
        keep = {(w.runner_id, w.dir) for w in self.run.runner_workspaces} - set(pairs)
        self.run.runner_workspaces = [w for w in self.run.runner_workspaces if (w.runner_id, w.dir) in keep]


class Tasks:
    def __init__(self) -> None:
        self.tasks: dict[str, dict] = {}

    async def get_task(self, key):
        return self.tasks.get(key)

    async def save_task(self, doc):
        self.tasks[doc["_id"]] = dict(doc)

    async def update_task(self, key, fields):
        self.tasks.setdefault(key, {}).update(fields)


SETTINGS = SimpleNamespace(acp_runner_wait_s=5, acp_quota_max_wait_s=86400, acp_quota_retry_s=60)


async def _step(
    runs: Runs | None = None, tasks: Tasks | None = None, acp_agent: str | None = "codex",
    agent_config: dict | None = None, settings: Any = SETTINGS, agent_input: dict | None = None,
    run_id: str = "run-1", resume_checkpoint: dict | None = None,
) -> dict:
    return await run_acp_agent(
        resume_checkpoint=resume_checkpoint,
        step={"id": "code"},
        agent_def=AgentDefinition(id="laptop-codex", default_runtime="runner", runner_id="rnr-1", protocol="acp", acp_agent=acp_agent,
                                  agent_input=agent_input or {}),
        input_data={"task": "fix it"},
        agent_config=agent_config or {"env_vars": {"SECRET": "x"}, "system_prompt": "be good"},
        runtime=None,
        run_id=run_id,
        task_key=f"{run_id}_code_0",
        callback_base_url="http://carrier",
        settings=settings,  # type: ignore[arg-type]
        run_repository=runs or Runs(),
        agent_task_repository=tasks or Tasks(),
    )


async def test_runner_step_runs_on_the_machine(server):
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["ok"])
    await fake.start()
    try:
        assert get_runner_hub().is_online("rnr-1")
        stored = await server.runners.get_runner("rnr-1")
        assert stored.labels["workspace"] == "/home/val/carrier-workspaces"
        out = await _step()
        assert out["result"] == '{"summary": "done"}'
        methods = [m for m, _ in fake.calls]
        assert methods[:4] == ["_proxy/launch", "initialize", "session/new", "session/prompt"]
        launch = dict(fake.calls)["_proxy/launch"]
        assert launch == {"agent": "codex"}
        new = dict(fake.calls)["session/new"]
        assert new["cwd"] == "/home/val/carrier-workspaces/run-1"
        assert "env_vars" not in new["_meta"]["carrier"]
    finally:
        await fake.stop()


async def test_a_finished_run_removes_its_directory_on_the_machine(server):
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["ok"])
    await fake.start()
    try:
        runs = Runs()
        await _step(runs=runs)
        # New path: workspace recorded via add_runner_workspace in runner_workspaces field.
        assert recorded_workspaces(runs.run) == [("rnr-1", "/home/val/carrier-workspaces/run-1")]
        # Legacy state path is no longer used when add_runner_workspace is present.
        assert recorded_workspaces(runs.run.state) == []
        assert await remove_run_workspaces("run-1", runs) == 1
        assert fake.removed == ["/home/val/carrier-workspaces/run-1"]
    finally:
        await fake.stop()


async def test_a_machine_that_keeps_the_directory_or_runs_an_older_proxy_does_not_fail_the_cleanup(server):
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["ok"])
    await fake.start()
    try:
        runs = Runs()
        await _step(runs=runs)
        fake.remove_result = {"removed": False, "reason": "disabled"}
        assert await remove_run_workspaces("run-1", runs) == 0
        fake.remove_result = None
        assert await remove_run_workspaces("run-1", runs) == 0
    finally:
        await fake.stop()
    # Offline machine: kept for its own clean-up, no error either.
    assert await remove_run_workspaces("run-1", runs) == 0


async def test_a_configured_acp_cwd_is_never_removed(server):
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["ok"])
    await fake.start()
    try:
        runs = Runs()
        await _step(runs=runs, agent_input={"acp_cwd": "/home/val/src/my-repo"})
        assert dict(fake.calls)["session/new"]["cwd"] == "/home/val/src/my-repo"
        assert recorded_workspaces(runs.run.state) == []
        assert await remove_run_workspaces("run-1", runs) == 0
        assert fake.removed == []
    finally:
        await fake.stop()


async def test_run_cleanup_removes_the_runner_workspaces(monkeypatch):
    import asyncio
    import app.application.runner_workspaces as runner_workspaces
    from app.services.agent_cleanup import cleanup_run_agents

    remove = AsyncMock(return_value=1)
    monkeypatch.setattr(runner_workspaces, "remove_run_workspaces", remove)
    monkeypatch.setattr("app.runtime.k8s.K8sRuntime.terminate_by_run_id", AsyncMock())
    monkeypatch.setattr("app.runtime.docker.DockerRuntime.terminate_by_run_id", AsyncMock())
    repo = Runs()
    await cleanup_run_agents("run-1", Settings(), run_repository=repo)
    # Workspace removal is fire-and-forget: drain the background task before asserting.
    await asyncio.gather(*list(runner_workspaces._background_tasks))
    # spawn_remove_run_workspaces passes workspace_snapshot and hub as keyword args.
    remove.assert_awaited_once_with("run-1", repo, workspace_snapshot=None, hub=None)


async def test_cleaning_up_a_run_stops_its_agent_on_the_machine(server, monkeypatch):
    """A run cleaned up from outside its step (taken over, terminated, a job
    attempt closed) must stop the agent on the runner, not only revoke its
    credentials: left alone it worked on blind and its result arrived later."""
    from app.infrastructure.acp.client import AcpConnectionLost
    from app.services.agent_cleanup import cleanup_run_agents

    monkeypatch.setattr("app.runtime.k8s.K8sRuntime.terminate_by_run_id", AsyncMock())
    monkeypatch.setattr("app.runtime.docker.DockerRuntime.terminate_by_run_id", AsyncMock())
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["hang"])
    await fake.start()
    try:
        step = asyncio.create_task(_step())

        async def prompted() -> bool:
            return bool(fake.prompts)

        await _until(prompted)
        (cid,) = fake.conns
        await cleanup_run_agents("run-1", Settings())
        assert fake.closed == [cid]
        # The step learns its agent is gone instead of waiting for its result.
        with pytest.raises(AcpConnectionLost):
            await asyncio.wait_for(step, 10)
        # Nothing of the run is left to stop.
        await cleanup_run_agents("run-1", Settings())
        assert fake.closed == [cid]
    finally:
        await fake.stop()


S3_CONFIG = {"system_prompt": "be good", "extra": {"s3_bucket": "ws-bucket", "s3_path": "runs/run-1/", "workspace_exclude": ["*.jpg"]}}


async def test_runner_syncs_the_s3_workspace_through_signed_urls(server, monkeypatch):
    signed: list[tuple] = []

    def fake_sign(bucket, obj, ttl):
        signed.append((bucket, obj, ttl))
        return "https://gcs/get?sig", "https://gcs/put?sig"

    monkeypatch.setattr(acp_runner_workspace, "_sign_urls", fake_sign)
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["ok"])
    await fake.start()
    try:
        runs = Runs()
        out = await _step(runs, agent_config=S3_CONFIG)
        launch = dict(fake.calls)["_proxy/launch"]
        assert launch["config"]["workspace"] == {
            "dir": "/home/val/carrier-workspaces/run-1",
            "download_url": "https://gcs/get?sig",
            "upload_url": "https://gcs/put?sig",
            "upload_headers": {"content-type": "application/gzip"},
            "exclude": ["*.jpg"],
        }
        assert signed == [("ws-bucket", "runs/run-1/workspace.tar.gz", 86400)]
        assert out["workspace_s3_path"] == "gs://ws-bucket/runs/run-1/workspace.tar.gz"
        progress = runs.run.state["_agent_progress_code"]
        assert "workspace restored from gs://ws-bucket/runs/run-1/workspace.tar.gz" in progress
    finally:
        await fake.stop()


async def test_runner_reports_the_files_the_agent_changed(server, monkeypatch):
    monkeypatch.setattr(acp_runner_workspace, "_sign_urls", lambda b, o, t: ("https://gcs/get", "https://gcs/put"))
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["ok", "ok"])
    fake.upload_result = {"event": "uploaded", "bytes": 10, "changes": {
        "added": ["summary.md"], "modified": ["a.txt"], "deleted": [],
        "added_count": 1, "modified_count": 1, "deleted_count": 0}}
    await fake.start()
    try:
        out = await _step(Runs(), agent_config=S3_CONFIG)
        assert out["workspace"] == {
            "path": "gs://ws-bucket/runs/run-1/workspace.tar.gz",
            "uploaded": True,
            "restore": "restored",
            "changes": {"added": ["summary.md"], "modified": ["a.txt"], "deleted": []},
        }
    finally:
        await fake.stop()


async def test_runner_reports_no_upload_when_nothing_changed(server, monkeypatch):
    monkeypatch.setattr(acp_runner_workspace, "_sign_urls", lambda b, o, t: ("https://gcs/get", "https://gcs/put"))
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["ok"])
    fake.upload_result = {"event": "unchanged"}
    await fake.start()
    try:
        out = await _step(Runs(), agent_config=S3_CONFIG)
        assert "workspace_s3_path" not in out
        assert out["workspace"]["uploaded"] is False
        assert out["workspace"]["changes"] == {"added": [], "modified": [], "deleted": []}
    finally:
        await fake.stop()


def test_workspace_changes_add_up_to_the_net_effect():
    from app.steps.acp_executor import _merge_workspace_changes

    acc = {"added": set(), "modified": set(), "deleted": set()}
    _merge_workspace_changes(acc, {"added": ["new", "tmp"], "modified": ["a"], "deleted": ["b"]})
    _merge_workspace_changes(acc, {"modified": ["new"], "deleted": ["tmp", "a"], "added": ["b"]})
    assert acc == {"added": {"new"}, "modified": {"b"}, "deleted": {"a"}}


async def test_runner_step_runs_without_sync_when_carrier_cannot_sign(server, monkeypatch):
    def no_key(bucket, obj, ttl):
        raise RuntimeError("no signer")

    monkeypatch.setattr(acp_runner_workspace, "_sign_urls", no_key)
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["ok"])
    await fake.start()
    try:
        runs = Runs()
        out = await _step(runs, agent_config=S3_CONFIG)
        assert "config" not in dict(fake.calls)["_proxy/launch"]
        assert "workspace_s3_path" not in out
        assert any(line.startswith("workspace not synced: carrier cannot sign") for line in runs.run.state["_agent_progress_code"])
    finally:
        await fake.stop()


async def test_runner_gets_no_backend_secrets_and_the_public_datasources_url(server):
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["ok"])
    await fake.start()
    settings = SimpleNamespace(
        **vars(SETTINGS),
        resolved_runner_mcp_datasources_url=lambda: "https://carrier.example.com/mcp/datasources",
    )
    try:
        await _step(settings=settings, agent_config={
            "env_vars": {"SECRET": "x"},
            "credentials": {"ANTHROPIC_API_KEY": "sk-backend"},
            "tools": [{"name": "github", "command": "gh", "env": {"GH_TOKEN": "ghp_backend"}}],
            "mcp_servers": [
                {"name": "datasources", "transport": "streamable_http", "url": "http://carrier.svc.cluster.local:8000/mcp/datasources", "api_key": "grant"},
                {"name": "github", "transport": "streamable_http", "url": "https://api.githubcopilot.com/mcp/"},
            ],
        })
        new = dict(fake.calls)["session/new"]
        meta = new["_meta"]["carrier"]
        assert "env_vars" not in meta and "credentials" not in meta
        assert meta["tools"] == [{"name": "github", "command": "gh", "env": {}}]
        urls = {s["name"]: s["url"] for s in new["mcpServers"]}
        assert urls == {"datasources": "https://carrier.example.com/mcp/datasources", "github": "https://api.githubcopilot.com/mcp/"}
        assert new["mcpServers"][0]["headers"] == [{"name": "Authorization", "value": "Bearer grant"}]
    finally:
        await fake.stop()


async def test_offline_runner_fails_the_step_after_waiting(server):
    await _runner(server)
    settings = SETTINGS
    try:
        SETTINGS.acp_runner_wait_s = 0.3
        runs = Runs()
        with pytest.raises(RuntimeError, match="offline"):
            await _step(runs)
        assert any("_runner_wait_code" in h for h in runs.history)
        assert "_runner_wait_code" not in runs.run.state
    finally:
        settings.acp_runner_wait_s = 5


async def test_revoking_closes_the_control_socket(server):
    _, token = await _runner(server)
    fake = FakeRunner(server, token, [])
    await fake.start()
    async with server.client("alice") as alice:
        assert (await alice.delete("/rnr-1")).status_code == 204
    await asyncio.sleep(0.1)
    assert fake.control.close_code == 4403
    with pytest.raises(websockets.InvalidStatus) as exc:
        await websockets.connect(server.ws, additional_headers={"Authorization": f"Bearer {token}"})
    assert exc.value.response.status_code == 403


OVERLOADED = {"code": -32603, "message": "Internal error", "data": {
    "message": "The server is overloaded, try again later.", "codex_error_info": "server_overloaded"}}


async def test_usage_limit_ends_the_step_and_marks_the_runner(server):
    """Out of quota: the step ends with a classified limit; the workflow's quota queue decides the rest."""
    from app.application.concurrency import set_concurrency_backend
    from app.infrastructure.orchestration.usage_limits import UsageLimitError
    from app.infrastructure.persistence.concurrency_backend import InMemoryConcurrencyBackend

    _, token = await _runner(server)
    await server.runners.update_runner("rnr-1", {"agent_concurrency": {"codex": 1}})
    leases = InMemoryConcurrencyBackend()
    set_concurrency_backend(leases)
    fake = FakeRunner(server, token, ["limit"])
    await fake.start()
    try:
        tasks = Tasks()
        with pytest.raises(UsageLimitError) as exc:
            await _step(tasks=tasks)
        assert exc.value.limit.kind == "usage_limit" and exc.value.limit.resets_at is not None
        assert exc.value.limit.resume_at > exc.value.limit.resets_at
        assert (await server.runners.get_runner("rnr-1")).limits["codex"].kind == "usage_limit"
        # Not re-attachable, and the runtime slot is free.
        assert tasks.tasks["run-1_code_0"]["status"] == "limited" and tasks.tasks["run-1_code_0"]["acp"] is None
        assert leases.docs["runner:rnr-1:codex"]["holders"] == []
    finally:
        set_concurrency_backend(None)
        await fake.stop()


async def test_a_transient_overload_waits_and_continues_in_the_same_session(server, monkeypatch):
    _, token = await _runner(server)
    waits: list[float] = []

    async def fake_sleep(seconds: float) -> None:
        waits.append(seconds)

    monkeypatch.setattr(acp_executor, "_sleep", fake_sleep)
    fake = FakeRunner(server, token, ["limit", "ok"])
    fake.LIMIT_ERROR = OVERLOADED
    await fake.start()
    try:
        out = await _step(Runs())
        assert out["result"] == '{"summary": "done"}'
        assert waits == [60]
        assert [p["prompt"][0]["text"] for p in fake.prompts][1] == CONTINUE_PROMPT
        assert [m for m, _ in fake.calls].count("session/new") == 1
        assert (await server.runners.get_runner("rnr-1")).limits == {}
    finally:
        await fake.stop()


async def test_a_step_waiting_out_an_overload_gives_up_its_runtime_slot(server, monkeypatch):
    from app.application.concurrency import set_concurrency_backend
    from app.infrastructure.persistence.concurrency_backend import InMemoryConcurrencyBackend

    _, token = await _runner(server)
    await server.runners.update_runner("rnr-1", {"agent_concurrency": {"codex": 1}})
    leases = InMemoryConcurrencyBackend()
    set_concurrency_backend(leases)
    holders_while_parked: list[int] = []

    async def fake_sleep(seconds: float) -> None:
        rows = await leases.list_keys(datetime.now(timezone.utc))
        holders_while_parked.append(sum(len(r["holders"]) for r in rows))

    monkeypatch.setattr(acp_executor, "_sleep", fake_sleep)
    fake = FakeRunner(server, token, ["limit", "ok"])
    fake.LIMIT_ERROR = OVERLOADED
    await fake.start()
    try:
        out = await _step()
        assert out["result"] == '{"summary": "done"}'
        # Waiting: the slot of runner:rnr-1:codex was free for others.
        assert holders_while_parked == [0]
        assert leases.docs["runner:rnr-1:codex"]["holders"] == []
    finally:
        set_concurrency_backend(None)
        await fake.stop()


async def test_an_overload_wait_reloads_the_session_when_the_connection_is_gone(server, monkeypatch):
    _, token = await _runner(server)

    async def slow_sleep(seconds: float) -> None:
        await asyncio.sleep(2.5)  # long enough for the old connection to be declared lost

    monkeypatch.setattr(acp_executor, "_sleep", slow_sleep)
    fake = FakeRunner(server, token, ["limit", "ok"])
    fake.LIMIT_ERROR = OVERLOADED
    fake.forget_after_limit = True
    await fake.start()
    try:
        out = await _step()
        assert out["result"] == '{"summary": "done"}'
        methods = [m for m, _ in fake.calls]
        assert "session/load" in methods
        assert methods.index("session/load") < len(methods) - 1
        load = dict(fake.calls)["session/load"]
        assert load["sessionId"] == "s1"
        assert fake.prompts[-1]["prompt"][0]["text"] == CONTINUE_PROMPT
        assert "HISTORY" not in out["result"]
    finally:
        await fake.stop()


async def test_config_options_are_reapplied_on_reload_and_a_refusal_does_not_end_the_session(server, monkeypatch):
    """A reloaded session is mid-task: a refused option is logged, the work goes on."""
    _, token = await _runner(server)

    async def slow_sleep(seconds: float) -> None:
        await asyncio.sleep(2.5)

    monkeypatch.setattr(acp_executor, "_sleep", slow_sleep)
    fake = FakeRunner(server, token, ["limit", "ok"])
    fake.LIMIT_ERROR = OVERLOADED
    fake.forget_after_limit = True
    fake.refuse_config_on_load = True
    await fake.start()
    try:
        out = await _step(agent_input={"acp_config_options": {"model": "gpt-6-luna"}})
        assert out["result"] == '{"summary": "done"}'
        methods = [m for m, _ in fake.calls]
        sets = [i for i, m in enumerate(methods) if m == "session/set_config_option"]
        assert len(sets) == 2  # new session, then the reloaded one
        assert methods.index("session/new") < sets[0] < methods.index("session/prompt")
        assert methods.index("session/load") < sets[1]
        assert fake.prompts[-1]["prompt"][0]["text"] == CONTINUE_PROMPT
    finally:
        await fake.stop()


async def test_start_hook_fires_once_after_the_slot_is_acquired(server):
    """A step's on_start_publish: when the agent starts, after any queue."""
    from app.application.concurrency import set_concurrency_backend
    from app.infrastructure.persistence.concurrency_backend import InMemoryConcurrencyBackend
    from app.steps.agent_start import agent_on_start

    _, token = await _runner(server)
    await server.runners.update_runner("rnr-1", {"agent_concurrency": {"codex": 1}})
    leases = InMemoryConcurrencyBackend()
    set_concurrency_backend(leases)
    fired: list[int] = []

    async def hook() -> None:
        rows = await leases.list_keys(datetime.now(timezone.utc))
        fired.append(sum(len(r["holders"]) for r in rows))

    fake = FakeRunner(server, token, ["ok"])
    await fake.start()
    reset = agent_on_start.set(hook)
    try:
        out = await _step()
        assert out["result"] == '{"summary": "done"}'
        assert fired == [1]  # once, while holding the slot
        methods = [m for m, _ in fake.calls]
        assert "session/new" in methods
    finally:
        agent_on_start.reset(reset)
        set_concurrency_backend(None)
        await fake.stop()


async def test_a_step_stopped_by_a_limit_starts_a_new_session_when_resumed(server, monkeypatch):
    """A task left by a usage limit is not re-attached: the resumed step starts over, told why."""
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["ok"])
    await fake.start()
    try:
        tasks = Tasks()
        tasks.tasks["run-1_code_0"] = {"_id": "run-1_code_0", "status": "waiting_for_quota", "acp": {
            "agent_url": None, "token": None, "runner_id": "rnr-1", "connection_id": "c-old", "session_id": "s1",
            "prompt_id": 5, "next_id": 6, "received": 1,
            "quota": {"kind": "usage_limit", "message": "limit", "resets_at": None, "resume_at": None},
        }}
        out = await _step(tasks=tasks)
        assert out["result"] == '{"summary": "done"}'
        methods = [m for m, _ in fake.calls]
        assert "session/new" in methods and "session/load" not in methods
        assert fake.prompts[0]["prompt"][0]["text"] != CONTINUE_PROMPT
        assert tasks.tasks["run-1_code_0"]["status"] == "finished"
    finally:
        await fake.stop()


async def test_quota_exhausted_fails_and_marks_the_agent(server):
    _, token = await _runner(server)
    fake = FakeRunner(server, token, ["limit"])
    fake.LIMIT_ERROR = {"code": -32603, "message": "Internal error", "data": {
        "message": "You hit your spend cap set in your workspace. Increase your spend cap to continue.",
        "codex_error_info": "usage_limit_exceeded"}}
    await fake.start()
    try:
        from app.infrastructure.orchestration.usage_limits import UsageLimitError

        with pytest.raises(UsageLimitError) as exc:
            await _step()
        assert exc.value.limit.kind == "credits_exhausted" and "spend cap" in exc.value.limit.message
        limits = (await server.runners.get_runner("rnr-1")).limits
        assert limits["codex"].kind == "quota_exhausted"
    finally:
        await fake.stop()


# ─── acp-web-proxy updates ───────────────────────────────────────────────────

SHA_OLD = "a" * 40
SHA_NEW = "b" * 40


class UpdatingRunner:
    """A control socket that registers like acp-web-proxy 0.5 and scripts its answer to _proxy/update."""

    def __init__(self, s: Server, token: str, *, commit: str = SHA_OLD, answer: dict | None = None,
                 updates: dict | None = None, supports: bool = True) -> None:
        self.s, self.token, self.commit = s, token, commit
        self.answer = answer if answer is not None else {"accepted": True, "state": "accepted"}
        self.updates = updates if updates is not None else {"mode": "carrier", "source": "github:comtihon/acp-web-proxy", "supervised": True}
        self.supports = supports
        self.requests: list[dict] = []
        self.control = None
        self.task: asyncio.Task | None = None

    async def start(self) -> None:
        self.control = await websockets.connect(self.s.ws, additional_headers={"Authorization": f"Bearer {self.token}"})
        params = {"runner_id": "rnr-1", "agents": ["claude"], "version": "0.5.0", "commit": self.commit}
        if self.supports:
            params["updates"] = self.updates
        await self.control.send(json.dumps({"jsonrpc": "2.0", "id": "register", "method": "_proxy/register", "params": params}))
        assert json.loads(await self.control.recv())["result"]["runner_id"] == "rnr-1"
        self.task = asyncio.create_task(self._loop())

    async def _loop(self) -> None:
        async for raw in self.control:
            msg = json.loads(raw)
            if msg.get("method") == "_proxy/update":
                self.requests.append(msg["params"])
                if self.supports:
                    await self.control.send(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": self.answer}))
                else:
                    await self.control.send(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": "unknown method _proxy/update"}}))

    async def notify(self, params: dict) -> None:
        await self.control.send(json.dumps({"jsonrpc": "2.0", "method": "_proxy/update_status", "params": params}))

    async def stop(self) -> None:
        if self.task:
            self.task.cancel()
        if self.control is not None:
            await self.control.close()


async def _until(pred, timeout: float = 3.0) -> None:
    end = asyncio.get_running_loop().time() + timeout
    while not await pred():
        assert asyncio.get_running_loop().time() < end, "timed out"
        await asyncio.sleep(0.02)


async def _status(s: Server) -> Any:
    r = await s.runners.get_runner("rnr-1")
    return r.update_status


async def test_runner_reports_commit_and_update_settings(server):
    _, token = await _runner(server)
    fake = UpdatingRunner(server, token)
    await fake.start()
    try:
        async with server.client("alice") as alice:
            data = (await alice.get("/rnr-1")).json()
        assert data["commit"] == SHA_OLD
        assert data["proxy"]["updates"] == {"mode": "carrier", "source": "github:comtihon/acp-web-proxy", "supervised": True}
        assert data["proxy"]["target"] is None and data["proxy"]["up_to_date"] is None
        assert fake.requests == []
    finally:
        await fake.stop()


async def test_setting_a_runner_version_asks_the_connected_runner(server):
    _, token = await _runner(server)
    fake = UpdatingRunner(server, token)
    await fake.start()
    try:
        async with server.client("alice") as alice:
            r = await alice.put("/proxy-version", json={"ref": "v0.6.0", "sha": SHA_NEW, "runner_ids": ["rnr-1"]})
        assert r.status_code == 200, r.text
        assert r.json()["asked"] == {"rnr-1": "accepted"}
        assert fake.requests == [{"ref": "v0.6.0", "sha": SHA_NEW}]
        assert (await _status(server)).state == "accepted"
        await fake.notify({"state": "installing", "ref": "v0.6.0", "sha": SHA_NEW})
        await _until(lambda: _is(server, "installing"))
        await fake.notify({"state": "failed", "ref": "v0.6.0", "sha": SHA_NEW, "error": "rolled back: did not connect"})
        await _until(lambda: _is(server, "failed"))
        assert (await _status(server)).error == "rolled back: did not connect"
        async with server.client("alice") as alice:
            listing = (await alice.get("/proxy-version")).json()
        row = listing["runners"][0]
        assert row["target"] == {"ref": "v0.6.0", "sha": SHA_NEW, "source": "runner"}
        assert row["up_to_date"] is False and row["update_status"]["state"] == "failed"
    finally:
        await fake.stop()

    # A failed release is not asked for again on reconnect, only on retry.
    again = UpdatingRunner(server, token)
    await again.start()
    try:
        await asyncio.sleep(0.2)
        assert again.requests == []
        async with server.client("alice") as alice:
            assert (await alice.post("/rnr-1/update")).json()["outcome"] == "accepted"
        assert again.requests == [{"ref": "v0.6.0", "sha": SHA_NEW}]
    finally:
        await again.stop()


async def _is(s: Server, state: str) -> bool:
    st = await _status(s)
    return st is not None and st.state == state


async def test_default_version_reaches_a_runner_when_it_connects_and_done_when_it_runs_it(server):
    _, token = await _runner(server)
    async with server.client("admin") as admin:
        r = await admin.put("/proxy-version", json={"ref": "v0.6.0", "sha": SHA_NEW})
    assert r.status_code == 200, r.text
    assert r.json()["asked"] == {"rnr-1": "offline; asked when it connects"}
    fake = UpdatingRunner(server, token)
    await fake.start()
    try:
        await _until(lambda: _has_requests(fake))
        assert fake.requests == [{"ref": "v0.6.0", "sha": SHA_NEW}]
    finally:
        await fake.stop()
    # The new version connects.
    new = UpdatingRunner(server, token, commit=SHA_NEW)
    await new.start()
    try:
        await _until(lambda: _is(server, "done"))
        assert new.requests == []
        async with server.client("alice") as alice:
            assert (await alice.get("/rnr-1")).json()["proxy"]["up_to_date"] is True
    finally:
        await new.stop()


async def _has_requests(fake: UpdatingRunner) -> bool:
    return bool(fake.requests)


async def test_only_admins_set_the_default_and_owners_their_runners(server, monkeypatch):
    import app.infrastructure.auth.authorization as authorization

    from app.infrastructure.auth.authorization import Permission, get_current_subject
    real = authorization.missing_permission
    monkeypatch.setattr(
        authorization, "missing_permission",
        lambda p: p if p == Permission.ADMIN and getattr(get_current_subject(), "id", None) != "admin" else real(p),
    )
    await _runner(server)
    async with server.client("bob") as bob:
        assert (await bob.put("/proxy-version", json={"ref": "v0.6.0", "sha": SHA_NEW})).status_code == 403
        assert (await bob.put("/proxy-version", json={"ref": "v0.6.0", "sha": SHA_NEW, "runner_ids": ["rnr-1"]})).status_code == 404
    async with server.client("alice") as alice:
        assert (await alice.put("/proxy-version", json={"ref": "main", "sha": SHA_NEW, "runner_ids": ["rnr-1"]})).status_code == 400
        assert (await alice.put("/proxy-version", json={"ref": "v0.6.0", "sha": "abc", "runner_ids": ["rnr-1"]})).status_code == 400


async def test_machines_that_refuse_or_cannot_update(server):
    _, token = await _runner(server)
    off = UpdatingRunner(server, token, updates={"mode": "off", "source": "x", "supervised": True})
    await off.start()
    try:
        async with server.client("alice") as alice:
            r = await alice.put("/proxy-version", json={"ref": "v0.6.0", "sha": SHA_NEW, "runner_ids": ["rnr-1"]})
        assert r.json()["asked"] == {"rnr-1": "updates off on the machine"}
        assert off.requests == []
        assert (await _status(server)).state == "refused"
    finally:
        await off.stop()
    old = UpdatingRunner(server, token, supports=False)
    await old.start()
    try:
        async with server.client("alice") as alice:
            assert (await alice.post("/rnr-1/update")).json()["outcome"] == "unsupported"
        assert "install" in (await _status(server)).error
    finally:
        await old.stop()
    busy = UpdatingRunner(server, token, answer={"accepted": False, "state": "refused", "reason": "another update is in progress"})
    await busy.start()
    try:
        async with server.client("alice") as alice:
            assert (await alice.post("/rnr-1/update")).json()["outcome"] == "refused"
        assert (await _status(server)).error == "another update is in progress"
    finally:
        await busy.stop()


async def test_resolve_ref_looks_up_the_tag_commit():
    from app.application.runner_updates import UpdateError, resolve_ref

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith("/commits/v0.6.0"):
            return httpx.Response(200, json={"sha": SHA_NEW})
        return httpx.Response(404, json={})

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as client:
        assert await resolve_ref("v0.6.0", None, repo="o/r", client=client) == ("v0.6.0", SHA_NEW)
        with pytest.raises(UpdateError):
            await resolve_ref("v9.9.9", None, repo="o/r", client=client)
    with pytest.raises(UpdateError):
        await resolve_ref("main", SHA_NEW, repo="o/r")


async def test_runner_without_auto_update_keeps_its_version_until_turned_back_on(server):
    _, token = await _runner(server)
    fake = UpdatingRunner(server, token)
    await fake.start()
    try:
        async with server.client("alice") as alice:
            r = await alice.patch("/rnr-1", json={"proxy_auto_update": False})
            assert r.status_code == 200, r.text
            assert r.json()["proxy_auto_update"] is False and r.json()["proxy"]["auto_update"] is False
        async with server.client("admin") as admin:
            r = await admin.put("/proxy-version", json={"ref": "v0.6.0", "sha": SHA_NEW})
        assert r.json()["asked"] == {}
        await asyncio.sleep(0.1)
        assert fake.requests == []
        async with server.client("alice") as alice:
            listing = (await alice.get("/proxy-version")).json()
            assert listing["runners"][0]["target"] is None
            assert listing["auto_update"]["enabled"] is True
            # Turned back on: it catches up with the default at once.
            await alice.patch("/rnr-1", json={"proxy_auto_update": True})
        await _until(lambda: _has_requests(fake))
        assert fake.requests == [{"ref": "v0.6.0", "sha": SHA_NEW}]
    finally:
        await fake.stop()


async def test_only_the_owner_turns_auto_update_off(server):
    await _runner(server)
    await server.runners.update_runner("rnr-1", {"visibility": "public"})
    async with server.client("bob") as bob:
        assert (await bob.patch("/rnr-1", json={"proxy_auto_update": False})).status_code == 403


async def test_an_agent_waiting_for_a_human_frees_its_runtime(server):
    """Waiting for an answer: the concurrency slot is free for others and the quota counts as answered."""
    from app.api.routes import agent_callbacks as cb
    from app.application.concurrency import set_concurrency_backend
    from app.infrastructure.orchestration import usage_limits as ul
    from app.infrastructure.persistence.concurrency_backend import InMemoryConcurrencyBackend

    _, token = await _runner(server)
    await server.runners.update_runner("rnr-1", {"agent_concurrency": {"codex": 1}})
    leases = InMemoryConcurrencyBackend()
    set_concurrency_backend(leases)
    answered: list[bool] = []

    async def on_answered() -> None:
        answered.append(True)

    from app.services import agent_inbox

    agent_inbox.answer_events.pop("run-1", None)  # an earlier test's event belongs to its event loop
    cb._answers.pop("run-1", None)
    runs = Runs()
    runs.run.kind, runs.run.parent_run_id = "workflow", None
    fake = FakeRunner(server, token, ["ask"])
    await fake.start()
    token_ctx = ul.runtime_answered.set(on_answered)
    try:
        step = asyncio.create_task(_step(runs))
        for _ in range(200):
            if "_pending_question" in runs.run.state:
                break
            await asyncio.sleep(0.02)
        assert runs.run.state["_pending_question"]["question"] == "which branch?"
        assert answered == [True]
        assert leases.docs["runner:rnr-1:codex"]["holders"] == []  # free while it waits
        cb._answers["run-1"] = "main"
        cb._get_or_create_event("run-1").set()
        out = await asyncio.wait_for(step, 10)
        assert out["result"] == '{"summary": "done"}' and fake.answer == {"answer": "main"}
        assert leases.docs["runner:rnr-1:codex"]["holders"] == []  # released at the end again
    finally:
        ul.runtime_answered.reset(token_ctx)
        set_concurrency_backend(None)
        await fake.stop()


async def test_an_answer_after_the_step_ended_does_not_take_the_slot_back(server):
    """The question handler outlives the step: a late answer must leave the slot free."""
    from app.api.routes import agent_callbacks as cb
    from app.application.concurrency import set_concurrency_backend
    from app.infrastructure.persistence.concurrency_backend import InMemoryConcurrencyBackend

    _, token = await _runner(server)
    await server.runners.update_runner("rnr-1", {"agent_concurrency": {"codex": 1}})
    leases = InMemoryConcurrencyBackend()
    set_concurrency_backend(leases)
    from app.services import agent_inbox

    agent_inbox.answer_events.pop("run-1", None)  # an earlier test's event belongs to its event loop
    cb._answers.pop("run-1", None)
    runs = Runs()
    runs.run.kind, runs.run.parent_run_id = "workflow", None
    fake = FakeRunner(server, token, ["ask"])
    await fake.start()
    try:
        step = asyncio.create_task(_step(runs))
        for _ in range(200):
            if "_pending_question" in runs.run.state:
                break
            await asyncio.sleep(0.02)
        assert "_pending_question" in runs.run.state
        step.cancel()  # the run is cancelled while the question waits
        with pytest.raises(asyncio.CancelledError):
            await step
        cb._answers["run-1"] = "main"  # the human answers anyway
        cb._get_or_create_event("run-1").set()
        for _ in range(50):
            await asyncio.sleep(0.02)
        assert leases.docs["runner:rnr-1:codex"]["holders"] == []  # nobody holds it forever
    finally:
        set_concurrency_backend(None)
        await fake.stop()


async def _wait_question(runs) -> None:
    for _ in range(200):
        if "_pending_question" in runs.run.state:
            return
        await asyncio.sleep(0.02)
    raise AssertionError("the agent never asked")


async def test_asking_that_fails_still_takes_the_slot_back(server, monkeypatch):
    """The turn goes on after a failed question, so it must hold its slot again."""
    from app.application.concurrency import set_concurrency_backend
    from app.infrastructure.persistence.concurrency_backend import InMemoryConcurrencyBackend
    from app.steps import acp_executor

    async def broken_ask(*args, **kwargs):
        raise RuntimeError("the run store is down")

    monkeypatch.setattr(acp_executor, "_ask_human", broken_ask)
    _, token = await _runner(server)
    await server.runners.update_runner("rnr-1", {"agent_concurrency": {"codex": 1}})
    leases = InMemoryConcurrencyBackend()
    set_concurrency_backend(leases)
    taken: list[int] = []
    real = leases.try_acquire

    async def counting(key, entry, *args, **kwargs):
        res = await real(key, entry, *args, **kwargs)
        if res.acquired:
            taken.append(len(leases.docs[key]["holders"]))
        return res

    leases.try_acquire = counting  # type: ignore[method-assign]
    fake = FakeRunner(server, token, ["ask"])
    await fake.start()
    try:
        out = await asyncio.wait_for(_step(), 10)
        assert out["result"] == '{"summary": "done"}'
        assert len(taken) == 2  # at the start, and again after the failed question
        assert leases.docs["runner:rnr-1:codex"]["holders"] == []
    finally:
        set_concurrency_backend(None)
        await fake.stop()


async def test_a_handler_queued_for_the_slot_leaves_the_queue_when_the_step_ends(server):
    """Answered while the runtime is busy, then the run is cancelled: no waiter is left behind."""
    from app.api.routes import agent_callbacks as cb
    from app.application.concurrency import set_concurrency_backend
    from app.infrastructure.persistence.concurrency_backend import InMemoryConcurrencyBackend
    from app.services import agent_inbox

    agent_inbox.answer_events.pop("run-1", None)
    cb._answers.pop("run-1", None)
    _, token = await _runner(server)
    await server.runners.update_runner("rnr-1", {"agent_concurrency": {"codex": 1}})
    leases = InMemoryConcurrencyBackend()
    set_concurrency_backend(leases)
    runs = Runs()
    runs.run.kind, runs.run.parent_run_id = "workflow", None
    fake = FakeRunner(server, token, ["ask"])
    await fake.start()
    key = "runner:rnr-1:codex"
    try:
        fast = SimpleNamespace(**vars(SETTINGS), agent_concurrency_poll_s=0.05)
        step = asyncio.create_task(_step(runs, settings=fast))
        await _wait_question(runs)
        # Someone else takes the free slot while the question waits.
        other = {"id": "other-run", "run_id": "other-run"}
        assert (await leases.try_acquire(key, other, 1, datetime.now(timezone.utc), 60)).acquired
        cb._answers["run-1"] = "main"
        cb._get_or_create_event("run-1").set()
        for _ in range(100):
            if leases.docs[key]["queue"]:
                break
            await asyncio.sleep(0.02)
        assert len(leases.docs[key]["queue"]) == 1  # the handler waits for the slot
        step.cancel()
        with pytest.raises(asyncio.CancelledError):
            await step
        await asyncio.sleep(0.5)  # many polls: a waiter left behind would be back in the queue
        assert leases.docs[key]["queue"] == []
        assert [h["id"] for h in leases.docs[key]["holders"]] == ["other-run"]
    finally:
        set_concurrency_backend(None)
        await fake.stop()


async def test_taking_the_slot_back_retries_while_the_lease_store_fails(server, monkeypatch):
    """The answer came but the lease store is down for a moment: retry, never go on unleased."""
    from app.api.routes import agent_callbacks as cb
    from app.application.concurrency import set_concurrency_backend
    from app.infrastructure.persistence.concurrency_backend import InMemoryConcurrencyBackend
    from app.services import agent_inbox

    agent_inbox.answer_events.pop("run-1", None)
    cb._answers.pop("run-1", None)
    real_wait = asyncio.wait

    async def quick_wait(fs, *, timeout=None, return_when=asyncio.ALL_COMPLETED):
        return await real_wait(fs, timeout=min(timeout, 0.05) if timeout else timeout, return_when=return_when)

    monkeypatch.setattr("app.steps.acp_executor.asyncio.wait", quick_wait)  # no 5 s pause in the test
    _, token = await _runner(server)
    await server.runners.update_runner("rnr-1", {"agent_concurrency": {"codex": 1}})
    leases = InMemoryConcurrencyBackend()
    set_concurrency_backend(leases)
    calls = {"n": 0, "failed": 0}
    real = leases.try_acquire

    async def flaky(*args, **kwargs):
        calls["n"] += 1
        if calls["n"] == 2 and not calls["failed"]:  # the first take-back attempt
            calls["failed"] += 1
            raise ConnectionError("mongo is down")
        return await real(*args, **kwargs)

    leases.try_acquire = flaky  # type: ignore[method-assign]
    runs = Runs()
    runs.run.kind, runs.run.parent_run_id = "workflow", None
    fake = FakeRunner(server, token, ["ask"])
    await fake.start()
    try:
        step = asyncio.create_task(_step(runs))
        await _wait_question(runs)
        cb._answers["run-1"] = "main"
        cb._get_or_create_event("run-1").set()
        out = await asyncio.wait_for(step, 10)
        assert out["result"] == '{"summary": "done"}' and fake.answer == {"answer": "main"}
        assert calls["failed"] == 1 and calls["n"] >= 3  # failed once, then took it
        assert leases.docs["runner:rnr-1:codex"]["holders"] == []
    finally:
        set_concurrency_backend(None)
        await fake.stop()


async def _limited_attempt(server, token) -> tuple[Runs, dict]:
    """A first attempt that stops on the usage limit; its run and checkpoint."""
    from app.infrastructure.orchestration.usage_limits import UsageLimitError

    fake = FakeRunner(server, token, ["limit"])
    await fake.start()
    runs = Runs()
    try:
        with pytest.raises(UsageLimitError):
            await _step(runs=runs)
    finally:
        await fake.stop()
    return runs, runs.run.state[quota_checkpoint_key("code")]


async def test_a_usage_limit_leaves_a_checkpoint_of_the_session_directory_and_plan(server):
    _, token = await _runner(server)
    _, cp = await _limited_attempt(server, token)
    assert cp["session_id"] == "s1" and cp["runner_id"] == "rnr-1" and cp["acp_agent"] == "codex"
    assert cp["cwd"] == "/home/val/carrier-workspaces/run-1"
    assert cp["workspace_run_id"] == "run-1" and cp["task_key"] == "run-1_code_0"
    assert "port the shaders" in cp["plan"]
    assert any("half done" in line for line in cp["recent"])


async def test_the_next_attempt_reloads_the_session_in_the_same_directory(server):
    """A new attempt (a new run) goes on in the stopped session, with fresh grants, where its files are."""
    _, token = await _runner(server)
    _, cp = await _limited_attempt(server, token)
    fake = FakeRunner(server, token, ["ok"])
    await fake.start()
    runs = Runs()
    runs.run.id = "run-2"
    runs.run.state[quota_checkpoint_key("code")] = {"stale": True}
    try:
        out = await _step(runs=runs, run_id="run-2", resume_checkpoint=cp)
        assert out["result"] == '{"summary": "done"}'
        methods = [m for m, _ in fake.calls]
        assert "session/load" in methods and "session/new" not in methods
        load = dict(fake.calls)["session/load"]
        assert load["sessionId"] == "s1"
        assert load["cwd"] == "/home/val/carrier-workspaces/run-1"
        assert "carrier" in load["_meta"]
        assert [p["prompt"][0]["text"] for p in fake.prompts] == [CONTINUE_PROMPT]
        assert "HISTORY" not in out["result"]
        # Done: the checkpoint is gone, so a later visit starts normally.
        assert quota_checkpoint_key("code") not in runs.run.state
        # The reused directory stays recorded under the first attempt's run only:
        # cleaning up this one (e.g. after a restart) must not delete it.
        assert runs.run.runner_workspaces == []
    finally:
        await fake.stop()


async def test_an_agent_that_cannot_reload_starts_a_new_session_told_what_happened(server):
    _, token = await _runner(server)
    _, cp = await _limited_attempt(server, token)
    fake = FakeRunner(server, token, ["ok"])
    fake.load_session = False
    await fake.start()
    try:
        out = await _step(run_id="run-2", resume_checkpoint=cp)
        assert out["result"] == '{"summary": "done"}'
        methods = [m for m, _ in fake.calls]
        assert "session/load" not in methods
        new = dict(fake.calls)["session/new"]
        assert new["cwd"] == "/home/val/carrier-workspaces/run-1"
        first = fake.prompts[0]["prompt"][0]["text"]
        assert "fix it" in first and "Resumed after a usage limit" in first
        assert "port the shaders" in first and "half done" in first
    finally:
        await fake.stop()


async def test_a_refused_reload_falls_back_to_a_new_session(server):
    _, token = await _runner(server)
    _, cp = await _limited_attempt(server, token)
    fake = FakeRunner(server, token, ["ok"])
    fake.refuse_load = True
    await fake.start()
    try:
        out = await _step(run_id="run-2", resume_checkpoint=cp)
        assert out["result"] == '{"summary": "done"}'
        methods = [m for m, _ in fake.calls]
        assert methods.index("session/load") < methods.index("session/new")
        assert "Resumed after a usage limit" in fake.prompts[0]["prompt"][0]["text"]
    finally:
        await fake.stop()


async def test_a_checkpoint_of_another_machine_keeps_only_the_plan_and_the_archive():
    cp = {"agent_id": "a", "runner_id": "r", "acp_agent": "codex", "session_id": "s", "cwd": "/w/run-1",
          "workspace_run_id": "run-1", "plan": "p"}
    assert usable_checkpoint(cp, "a", "r", "codex") == cp
    assert usable_checkpoint(cp, "other-agent", "r", "codex") is None
    moved = usable_checkpoint(cp, "a", "another-machine", "codex")
    assert moved is not None and "session_id" not in moved and "cwd" not in moved
    assert moved["workspace_run_id"] == "run-1" and moved["plan"] == "p"
    assert usable_checkpoint(None, "a", "r", "codex") is None


async def test_a_second_limit_keeps_the_first_attempts_directory_session_and_archive(server):
    from app.infrastructure.orchestration.usage_limits import UsageLimitError

    _, token = await _runner(server)
    _, cp = await _limited_attempt(server, token)
    fake = FakeRunner(server, token, ["limit"])
    await fake.start()
    runs = Runs()
    runs.run.id = "run-2"
    try:
        with pytest.raises(UsageLimitError):
            await _step(runs=runs, run_id="run-2", resume_checkpoint=cp)
        again = runs.run.state[quota_checkpoint_key("code")]
        assert again["session_id"] == "s1" and again["cwd"] == "/home/val/carrier-workspaces/run-1"
        assert again["workspace_run_id"] == "run-1" and again["task_key"] == "run-2_code_0"
    finally:
        await fake.stop()
