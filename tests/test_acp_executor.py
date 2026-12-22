"""ACP agent steps: client, executor, and execute_agent_step routing."""

from __future__ import annotations

import asyncio
import json
from types import SimpleNamespace
from typing import Any

import pytest
from websockets.asyncio.server import ServerConnection, serve
from websockets.exceptions import ConnectionClosed

from app.domain.models.agent_definition import AgentDefinition
from app.infrastructure.acp.client import AcpConnection, AcpConnectionLost, to_ws_url
from app.steps.acp_executor import (
    build_prompt_text,
    has_expected_fields,
    pick_permission_option,
    run_acp_agent,
    to_acp_mcp_servers,
)


# ─── fake acp-web-proxy + agent ──────────────────────────────────────────────


class FakeProxy:
    """Speaks the proxy's wire protocol: numbered frames, replay on resume."""

    def __init__(self, *, drop_after_frames: int | None = None, answer_text: str = '{"summary": "done"}') -> None:
        self.frames: list[str] = []  # everything sent to the client, in order
        self.received: list[dict] = []
        self.headers_seen: list[dict] = []
        self.drop_after = drop_after_frames
        self.answer_text = answer_text
        self.client_answers: dict[Any, Any] = {}
        self._answer_events: dict[Any, asyncio.Event] = {}
        self.ws = None
        self.server = None
        self.port = 0
        self.prompts = 0
        self.token = None
        self.perm_command = "rm -rf /"
        self.perm_kind: str | None = None
        self.prompt_texts: list[str] = []
        self.modes: list[dict] = []
        self.fail_set_mode = False
        self.config_options: list[dict] = []
        self.fail_config_option = False

    async def start(self) -> None:
        self.server = await serve(self._handler, "127.0.0.1", 0, process_request=self._process, process_response=self._respond)
        self.port = self.server.sockets[0].getsockname()[1]

    async def stop(self) -> None:
        self.server.close()
        await self.server.wait_closed()

    def _process(self, connection, request):
        self.headers_seen.append(dict(request.headers))
        if request.headers.get("Authorization") != f"Bearer {self.token}":
            return connection.respond(401, "nope")
        return None

    def _respond(self, connection, request, response):
        response.headers["Acp-Connection-Id"] = "conn-1"
        return response

    async def _handler(self, ws):
        self.ws = ws
        last = int(ws.request.headers.get("Acp-Last-Seq") or 0)
        for frame in self.frames[last:]:
            await ws.send(frame)
        try:
            async for raw in ws:
                msg = json.loads(raw)
                self.received.append(msg)
                asyncio.ensure_future(self._on_client(msg))
        except ConnectionClosed:
            pass

    async def emit(self, obj: dict) -> None:
        frame = json.dumps(obj)
        self.frames.append(frame)
        if self.ws is not None:
            try:
                await self.ws.send(frame)
            except ConnectionClosed:
                pass
        if self.drop_after is not None and len(self.frames) == self.drop_after:
            self.drop_after = None
            await self.ws.close()

    async def ask_client(self, rid: Any, method: str, params: dict) -> Any:
        self._answer_events[rid] = asyncio.Event()
        await self.emit({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        await self._answer_events[rid].wait()
        return self.client_answers[rid]

    async def _on_client(self, msg: dict) -> None:
        if "method" not in msg:
            self.client_answers[msg["id"]] = msg.get("result", msg.get("error"))
            if msg["id"] in self._answer_events:
                self._answer_events[msg["id"]].set()
            return
        m, rid, p = msg["method"], msg.get("id"), msg.get("params") or {}
        reply = lambda result: self.emit({"jsonrpc": "2.0", "id": rid, "result": result})  # noqa: E731
        if m == "_proxy/launch":
            await reply({"connection_id": "conn-1", "agent": p.get("agent", "pi")})
        elif m == "initialize":
            await reply({"protocolVersion": 1, "agentCapabilities": {"mcpCapabilities": {"http": True, "sse": False}}})
        elif m == "session/new":
            self.session_new = p
            await reply({"sessionId": "sess-1"})
        elif m == "session/set_mode":
            self.modes.append(p)
            if self.fail_set_mode:
                await self.emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32602, "message": "unknown mode"}})
            else:
                await reply({})
        elif m == "session/set_config_option":
            self.config_options.append(p)
            if self.fail_config_option:
                await self.emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32602, "message": "Invalid params"}})
            else:
                await reply({"configOptions": []})
        elif m == "session/prompt":
            self.prompt_texts.append("".join(b.get("text", "") for b in p.get("prompt") or []))
            self.prompts += 1
            if self.prompts > 1:  # the output-protocol nudge
                await self.emit(_chunk('{"summary": "fixed"}'))
                await reply({"stopReason": "end_turn"})
                return
            await self.emit(_chunk("Looking around. "))
            await self.emit({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "sess-1", "update": {
                "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "bash ls", "kind": "execute", "status": "pending",
                "rawInput": {"command": "ls"}}}})
            perm = await self.ask_client(900, "session/request_permission", {"sessionId": "sess-1", "toolCall": {"toolCallId": "t1", "rawInput": {"command": self.perm_command}, **({"kind": self.perm_kind} if self.perm_kind else {})},
                                                                                 "options": [{"optionId": "y", "kind": "allow_once"}, {"optionId": "n", "kind": "reject_once"}]})
            self.permission_answer = perm
            await self.emit({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "sess-1", "update": {
                "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"}}})
            await self.emit(_chunk(self.answer_text))
            await reply({"stopReason": "end_turn", "_meta": {"carrier": {"usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}, "workspace_path": "gs://b/p"}}})
        elif m == "_proxy/shutdown":
            await reply({})


def _chunk(text: str) -> dict:
    return {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "sess-1", "update": {
        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}}


class FakeRuntime:
    def __init__(self, proxy: FakeProxy) -> None:
        self.proxy = proxy
        self.spawned: list[dict] = []
        self.terminated = 0

    async def spawn(self, agent_def, step, run_id, callback_base_url, extra_env=None):
        self.spawned.append(extra_env or {})
        self.proxy.token = (extra_env or {})["ACP_PROXY_TOKEN"]
        return f"http://127.0.0.1:{self.proxy.port}"

    async def terminate_by_run_id(self, agent_def, run_id):
        self.terminated += 1


class Repo:
    def __init__(self) -> None:
        self.runs: dict[str, Any] = {}

    async def get(self, run_id):
        return self.runs.get(run_id)

    async def update(self, run):
        self.runs[run.id] = run

    async def add_runner_workspace(self, run_id: str, rec: Any) -> None:
        """In-memory add_runner_workspace used by acp_executor workspace recording."""
        run = self.runs.get(run_id)
        if run is None:
            return
        pair = (rec.runner_id, rec.dir)
        existing = {(w.runner_id, w.dir) for w in (run.runner_workspaces or [])}
        if pair not in existing:
            run.runner_workspaces = list(run.runner_workspaces or []) + [rec]

    async def remove_runner_workspaces(self, run_id: str, pairs: list) -> None:
        """In-memory remove_runner_workspaces."""
        run = self.runs.get(run_id)
        if run is None:
            return
        pairs_set = set(pairs)
        run.runner_workspaces = [w for w in (run.runner_workspaces or [])
                                  if (w.runner_id, w.dir) not in pairs_set]


class TaskRepo:
    def __init__(self) -> None:
        self.tasks: dict[str, dict] = {}

    async def get_task(self, key):
        return self.tasks.get(key)

    async def save_task(self, doc):
        self.tasks[doc["_id"]] = dict(doc)

    async def update_task(self, key, fields):
        self.tasks.setdefault(key, {}).update(fields)


def _agent() -> AgentDefinition:
    return AgentDefinition(id="pi", default_runtime="k8s", protocol="acp", acp_agent="pi")


AGENT_CONFIG = {
    "system_prompt": "You are a coder.",
    "blocked_commands": ["rm"],
    "mcp_servers": [
        {"name": "datasources", "transport": "streamable_http", "url": "http://carrier/mcp/datasources", "api_key": "grant-jwt", "env": {}},
        {"name": "jira", "transport": "stdio", "command": ["jira-mcp", "--x"], "env": {"A": "1"}},
        {"name": "old", "transport": "sse", "url": "http://x/sse", "env": {}},
    ],
    "env_vars": {"FOO": "bar"},
}


async def _run(proxy: FakeProxy, step: dict | None = None, task_repo: TaskRepo | None = None, agent: AgentDefinition | None = None):
    runtime = FakeRuntime(proxy)
    repo = Repo()
    repo.runs["run-1"] = SimpleNamespace(id="run-1", state={}, touch=lambda: None)
    out = await run_acp_agent(
        step=step or {"id": "code"},
        agent_def=agent or _agent(),
        input_data={"task": "list files", "context": {"repo": "x"}},
        agent_config=AGENT_CONFIG,
        runtime=runtime,
        run_id="run-1",
        task_key="run-1_code_0",
        callback_base_url="http://carrier",
        settings=SimpleNamespace(),
        run_repository=repo,
        agent_task_repository=task_repo,
    )
    return out, runtime, repo


# ─── pure helpers ────────────────────────────────────────────────────────────


def test_mcp_servers_translate_to_acp_shapes():
    out = to_acp_mcp_servers(AGENT_CONFIG["mcp_servers"])
    assert out[0] == {"type": "http", "name": "datasources", "url": "http://carrier/mcp/datasources",
                      "headers": [{"name": "Authorization", "value": "Bearer grant-jwt"}]}
    assert out[1] == {"name": "jira", "command": "jira-mcp", "args": ["--x"], "env": [{"name": "A", "value": "1"}]}
    assert out[2]["type"] == "sse"


def test_prompt_text_puts_the_ask_first_and_sections_after():
    text = build_prompt_text({"request": "Fix bug", "plan": {"steps": [1]}, "_visit_counts": {}, "clarification_context": {"q": "a"}})
    assert text.startswith("Fix bug")
    assert "## plan" in text and "## Clarification context" in text and "_visit_counts" not in text


def test_permission_allows_unless_a_blocked_command_runs():
    opts = [{"optionId": "y", "kind": "allow_once"}, {"optionId": "n", "kind": "reject_once"}]
    assert pick_permission_option({"options": opts, "toolCall": {"rawInput": {"command": "ls -la"}}}, ["rm"])["outcome"]["optionId"] == "y"
    assert pick_permission_option({"options": opts, "toolCall": {"rawInput": {"command": "rm -rf /x"}}}, ["rm"])["outcome"]["optionId"] == "n"
    assert pick_permission_option({"options": opts, "toolCall": {"rawInput": {"command": "git rm-cache"}}}, ["rm"])["outcome"]["optionId"] == "y"
    assert pick_permission_option({"options": [], "toolCall": {}}, [])["outcome"] == {"outcome": "cancelled"}


def test_expected_fields_detection():
    assert has_expected_fields('```json\n{"summary": 1}\n```', ["summary"])
    assert has_expected_fields("summary: ok\nother: 1", ["summary"])
    assert not has_expected_fields("I did it.", ["summary"])
    assert has_expected_fields("anything", [])


def test_ws_url():
    assert to_ws_url("http://10.0.0.1:8000") == "ws://10.0.0.1:8000/acp"
    assert to_ws_url("https://h/") == "wss://h/acp"


# ─── end to end ──────────────────────────────────────────────────────────────


@pytest.mark.asyncio
async def test_full_turn_over_acp():
    proxy = FakeProxy()
    await proxy.start()
    try:
        out, runtime, repo = await _run(proxy, task_repo=TaskRepo())
    finally:
        await proxy.stop()
    assert out == {
        "result": '{"summary": "done"}',
        "token_usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15},
        "workspace_s3_path": "gs://b/p",
    }
    # A fresh per-run token reached the pod env and the handshake.
    env = runtime.spawned[0]
    assert env["FOO"] == "bar" and len(env["ACP_PROXY_TOKEN"]) > 20
    # session/new carried the converted MCP servers (SSE dropped: agent lacks it) and the config.
    sn = proxy.session_new
    assert [s["name"] for s in sn["mcpServers"]] == ["datasources", "jira"]
    assert sn["_meta"]["carrier"]["system_prompt"] == "You are a coder."
    assert sn["_meta"]["carrier"]["run_id"] == "run-1"
    # The blocked command was refused.
    assert proxy.permission_answer == {"outcome": {"outcome": "selected", "optionId": "n"}}
    # Progress reached the run, then the pod was shut down and terminated.
    progress = repo.runs["run-1"].state["_agent_progress_code"]
    assert any("bash ls" in p for p in progress) and any("Looking around" in p for p in progress)
    assert any(m.get("method") == "_proxy/shutdown" for m in proxy.received)
    assert runtime.terminated == 1


@pytest.mark.asyncio
async def test_output_protocol_nudge_asks_again_in_the_same_session():
    proxy = FakeProxy(answer_text="All done, files listed.")
    await proxy.start()
    try:
        out, _, _ = await _run(proxy, step={"id": "code", "output_mapping": {"summary": "summary"}})
    finally:
        await proxy.stop()
    assert proxy.prompts == 2
    assert out["result"] == '{"summary": "fixed"}'


@pytest.mark.asyncio
async def test_survives_a_socket_drop_mid_turn_via_replay():
    proxy = FakeProxy(drop_after_frames=6)
    await proxy.start()
    try:
        out, _, _ = await _run(proxy)
    finally:
        await proxy.stop()
    assert out["result"] == '{"summary": "done"}'
    resumed = [h for h in proxy.headers_seen if h.get("acp-connection-id")]
    assert resumed and resumed[0]["acp-connection-id"] == "conn-1"
    assert int(resumed[0]["acp-last-seq"]) >= 5  # resumed after what it had seen, not from scratch
    # The permission answer survived the drop.
    assert proxy.permission_answer == {"outcome": {"outcome": "selected", "optionId": "n"}}


@pytest.mark.asyncio
async def test_client_gives_up_when_proxy_refuses():
    proxy = FakeProxy()
    await proxy.start()
    proxy.token = "right"
    try:
        conn = AcpConnection(f"ws://127.0.0.1:{proxy.port}/acp", "wrong")
        with pytest.raises(AcpConnectionLost, match=r"proxy refused the connection \(HTTP 401\)"):
            await conn.connect()
    finally:
        await proxy.stop()


@pytest.mark.parametrize("close_code", [4001, 4409])
async def test_client_fails_pending_request_on_terminal_proxy_close(close_code: int) -> None:
    async def close_after_request(ws: ServerConnection) -> None:
        await ws.recv()
        await ws.close(code=close_code)

    async with serve(close_after_request, "127.0.0.1", 0) as server:
        port = server.sockets[0].getsockname()[1]
        conn = AcpConnection(f"ws://127.0.0.1:{port}/acp", None)
        try:
            await conn.connect()
            with pytest.raises(AcpConnectionLost, match=rf"close code {close_code}"):
                await conn.request("session/prompt", timeout=2)
            assert conn.lost
        finally:
            await conn.close()


@pytest.mark.asyncio
async def test_execute_agent_step_routes_acp_agents(monkeypatch):
    from app.steps import agent_executor

    captured = {}

    async def fake_run_acp_agent(**kw):
        captured.update(kw)
        return {"result": '{"summary": "ok"}'}

    monkeypatch.setattr("app.steps.acp_executor.run_acp_agent", fake_run_acp_agent)

    class Backend:
        async def get(self, _id):
            return _agent()

    settings = agent_executor.get_settings()
    out = await agent_executor.execute_agent_step(
        {"id": "code", "agent_id": "pi", "output_mapping": {"summary": "summary"}},
        {"request": "go"}, Backend(), "run-9", "http://carrier", settings=settings, use_meta_llm=False,
    )
    assert out["summary"] == "ok"
    assert captured["run_id"] == "run-9" and captured["agent_config"]["mcp_servers"] is not None


@pytest.mark.parametrize("runtime", ["runner", "pool"])
async def test_execute_agent_step_refuses_non_acp_agents_on_runners(runtime):
    # A runner or pool agent has no runtime to spawn into, so only ACP can drive it. This used to crash
    # with a NameError (the check read the agent config before it was built) instead of saying why.
    from app.steps import agent_executor

    class Backend:
        async def get(self, _id):
            return AgentDefinition(id="laptop-http", default_runtime=runtime, runner_id="rnr-1", protocol="http-poll")

    with pytest.raises(ValueError, match="runs on a runner and must use protocol 'acp'"):
        await agent_executor.execute_agent_step(
            {"id": "code", "agent_id": "laptop-http"},
            {"request": "go"}, Backend(), "run-9", "http://carrier",
            settings=agent_executor.get_settings(), use_meta_llm=False,
        )


# ─── messages from the orchestrator ──────────────────────────────────────────


class HangingProxy(FakeProxy):
    """The first turn runs until the client cancels it; later turns answer at once."""

    def __init__(self) -> None:
        super().__init__()
        self.first_prompt = asyncio.Event()
        self.cancelled = asyncio.Event()
        self.prompt_texts: list[str] = []

    async def _on_client(self, msg: dict) -> None:
        if msg.get("method") == "session/prompt":
            self.prompts += 1
            self.prompt_texts.append(msg["params"]["prompt"][0]["text"])
            reply = lambda result: self.emit({"jsonrpc": "2.0", "id": msg["id"], "result": result})  # noqa: E731
            if self.prompts == 1:
                self.first_prompt.set()
                await self.cancelled.wait()
                await reply({"stopReason": "cancelled"})
                return
            await self.emit(_chunk('{"summary": "switched approach"}'))
            await reply({"stopReason": "end_turn"})
            return
        if msg.get("method") == "session/cancel":
            self.cancelled.set()
            return
        await super()._on_client(msg)


@pytest.mark.asyncio
async def test_a_queued_message_becomes_the_agents_next_turn_in_the_same_session():
    from app.services import agent_inbox

    proxy = FakeProxy()
    await proxy.start()
    agent_inbox.push_message("run-1", "also cover the B case")
    try:
        out, _, _ = await _run(proxy)
    finally:
        await proxy.stop()
        agent_inbox.discard("run-1")
    prompts = [m for m in proxy.received if m.get("method") == "session/prompt"]
    assert len(prompts) == 2 and prompts[1]["params"]["sessionId"] == "sess-1"
    assert "also cover the B case" in prompts[1]["params"]["prompt"][0]["text"]
    assert out["result"] == '{"summary": "fixed"}'
    assert agent_inbox.take_messages("run-1") == []


@pytest.mark.asyncio
async def test_an_urgent_message_cancels_the_running_turn_and_takes_its_place():
    from app.services import agent_inbox

    proxy = HangingProxy()
    await proxy.start()
    try:
        task = asyncio.create_task(_run(proxy))
        await asyncio.wait_for(proxy.first_prompt.wait(), 5)
        agent_inbox.push_message("run-1", "stop: use the streaming API instead", interrupt=True)
        out, _, _ = await asyncio.wait_for(task, 5)
    finally:
        await proxy.stop()
        agent_inbox.discard("run-1")
    assert proxy.cancelled.is_set()
    assert proxy.prompts == 2 and "use the streaming API" in proxy.prompt_texts[1]
    assert out["result"] == '{"summary": "switched approach"}'


@pytest.mark.asyncio
async def test_claude_code_options_pass_through_untouched():
    options = {"disallowedTools": ["Edit", "Bash(foo:*)"], "anything": {"nested": 1}}
    agent = AgentDefinition(id="a", default_runtime="k8s", protocol="acp", acp_agent="claude",
                            agent_input={"claude_code_options": options})
    proxy = FakeProxy()
    await proxy.start()
    try:
        await _run(proxy, agent=agent)
    finally:
        await proxy.stop()
    assert proxy.session_new["_meta"]["claudeCode"] == {"options": options}


@pytest.mark.asyncio
async def test_no_claude_code_options_no_meta():
    proxy = FakeProxy()
    await proxy.start()
    try:
        await _run(proxy)
    finally:
        await proxy.stop()
    assert "claudeCode" not in proxy.session_new["_meta"]


# ─── per-agent ACP session options (agent_input) ─────────────────────────────


def _opt_agent(**agent_input) -> AgentDefinition:
    return AgentDefinition(id="pi", default_runtime="k8s", protocol="acp", acp_agent="pi", agent_input=agent_input)


def test_permission_rejects_configured_tool_kinds():
    opts = [{"optionId": "y", "kind": "allow_once"}, {"optionId": "n", "kind": "reject_once"}]
    edit = {"options": opts, "toolCall": {"kind": "edit", "rawInput": {"path": "a.py"}}}
    run = {"options": opts, "toolCall": {"kind": "execute", "rawInput": {"command": "pytest"}}}
    assert pick_permission_option(edit, [], ["edit", "delete"])["outcome"]["optionId"] == "n"
    assert pick_permission_option(edit, [])["outcome"]["optionId"] == "y"
    assert pick_permission_option(run, [], ["edit"])["outcome"]["optionId"] == "y"


@pytest.mark.asyncio
async def test_session_mode_is_set_right_after_session_new():
    proxy = FakeProxy()
    await proxy.start()
    try:
        await _run(proxy, agent=_opt_agent(acp_session_mode="read-only"))
    finally:
        await proxy.stop()
    assert proxy.modes == [{"sessionId": "sess-1", "modeId": "read-only"}]
    methods = [m.get("method") for m in proxy.received if m.get("method")]
    assert methods.index("session/set_mode") < methods.index("session/prompt")


@pytest.mark.asyncio
async def test_no_mode_configured_no_set_mode():
    proxy = FakeProxy()
    await proxy.start()
    try:
        await _run(proxy)
    finally:
        await proxy.stop()
    assert proxy.modes == []


@pytest.mark.asyncio
async def test_unknown_session_mode_fails_the_step():
    proxy = FakeProxy()
    proxy.fail_set_mode = True
    await proxy.start()
    try:
        with pytest.raises(RuntimeError, match="could not be put in mode 'nope'"):
            await _run(proxy, agent=_opt_agent(acp_session_mode="nope"))
    finally:
        await proxy.stop()
    assert proxy.prompts == 0


@pytest.mark.asyncio
async def test_config_options_are_set_on_the_new_session_before_the_prompt():
    proxy = FakeProxy()
    await proxy.start()
    try:
        await _run(proxy, agent=_opt_agent(acp_config_options={"model": "gpt-6-luna", "reasoning_effort": "low"}))
    finally:
        await proxy.stop()
    assert proxy.config_options == [
        {"sessionId": "sess-1", "configId": "model", "value": "gpt-6-luna"},
        {"sessionId": "sess-1", "configId": "reasoning_effort", "value": "low"},
    ]
    methods = [m.get("method") for m in proxy.received if m.get("method")]
    assert methods.index("session/set_config_option") < methods.index("session/prompt")


@pytest.mark.asyncio
async def test_step_session_options_override_the_agent_options_on_the_session():
    from app.domain.models.agent_usage import apply_session_options

    proxy = FakeProxy()
    await proxy.start()
    try:
        agent = apply_session_options(
            _opt_agent(acp_config_options={"model": "gpt-6.3-astra", "reasoning_effort": "high"}),
            {"id": "code", "model": "gpt-6-sol", "reasoning_effort": "medium"},
        )
        await _run(proxy, agent=agent)
    finally:
        await proxy.stop()
    assert proxy.config_options == [
        {"sessionId": "sess-1", "configId": "model", "value": "gpt-6-sol"},
        {"sessionId": "sess-1", "configId": "reasoning_effort", "value": "medium"},
    ]


@pytest.mark.asyncio
async def test_no_config_options_configured_none_sent():
    proxy = FakeProxy()
    await proxy.start()
    try:
        await _run(proxy)
    finally:
        await proxy.stop()
    assert proxy.config_options == []


@pytest.mark.asyncio
async def test_refused_config_option_on_a_new_session_fails_the_step_before_any_prompt():
    proxy = FakeProxy()
    proxy.fail_config_option = True
    await proxy.start()
    try:
        with pytest.raises(RuntimeError, match="refused session option model='nope'"):
            await _run(proxy, agent=_opt_agent(acp_config_options={"model": "nope"}))
    finally:
        await proxy.stop()
    assert proxy.prompts == 0


@pytest.mark.asyncio
async def test_system_prompt_in_prompt_heads_the_first_prompt_only_when_asked():
    proxy = FakeProxy()
    await proxy.start()
    try:
        await _run(proxy, agent=_opt_agent(system_prompt_in_prompt=True))
    finally:
        await proxy.stop()
    first = proxy.prompt_texts[0]
    assert first.startswith("## Your instructions\nYou are a coder.")
    assert "## Your task\nlist files" in first

    proxy = FakeProxy()
    await proxy.start()
    try:
        await _run(proxy)
    finally:
        await proxy.stop()
    assert "Your instructions" not in proxy.prompt_texts[0]
    assert proxy.prompt_texts[0].startswith("list files")


@pytest.mark.asyncio
@pytest.mark.parametrize("agent_input,command,kind,answer", [
    ({"reject_tool_kinds": ["edit"]}, "ls", "edit", "n"),
    ({"reject_tool_kinds": ["edit"]}, "ls", "execute", "y"),
    ({"blocked_commands": ["deploy-prod"]}, "./deploy-prod --now", "execute", "n"),
    ({}, "./deploy-prod --now", "execute", "y"),
])
async def test_agent_configured_permission_rules(agent_input, command, kind, answer):
    proxy = FakeProxy()
    proxy.perm_command = command
    proxy.perm_kind = kind
    await proxy.start()
    try:
        _, _, repo = await _run(proxy, agent=_opt_agent(**agent_input))
    finally:
        await proxy.stop()
    assert proxy.permission_answer == {"outcome": {"outcome": "selected", "optionId": answer}}
    refused = any("permission refused" in p for p in repo.runs["run-1"].state["_agent_progress_code"])
    assert refused is (answer == "n")
