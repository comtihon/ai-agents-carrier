"""ACP session/update -> progress lines: tool calls say what they run, failures say why."""

from __future__ import annotations

from app.steps.acp_executor import _apply_update, _ProgressSink


def _feed(*updates: dict) -> _ProgressSink:
    sink = _ProgressSink(None, "run-1", "code")
    chunks: list[str] = []
    turn_text: list[str] = []
    for update in updates:
        _apply_update(update, sink, chunks, turn_text)
    return sink


def test_terminal_tool_call_shows_the_command():
    sink = _feed({
        "sessionUpdate": "tool_call", "toolCallId": "toolu_1", "title": "Terminal", "kind": "execute",
        "rawInput": {"command": "uv run pytest -q tests/unit", "description": "Run unit tests"},
    })
    assert sink.pending == ["🔧 Terminal: uv run pytest -q tests/unit"]


def test_terminal_description_when_no_command():
    sink = _feed({
        "sessionUpdate": "tool_call", "toolCallId": "t", "title": "Terminal", "kind": "execute",
        "rawInput": {"description": "List files"},
    })
    assert sink.pending == ["🔧 Terminal: List files"]


def test_input_streamed_in_a_later_update_is_shown_once():
    # Claude Code sends the tool_call with empty input, then an update with it.
    sink = _feed(
        {"sessionUpdate": "tool_call", "toolCallId": "t", "title": "Terminal", "kind": "execute", "rawInput": {}},
        {"sessionUpdate": "tool_call_update", "toolCallId": "t", "title": "`git status`",
         "kind": "execute", "rawInput": {"command": "git status"}},
        {"sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "in_progress",
         "rawInput": {"command": "git status"}},
        {"sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "completed"},
    )
    assert sink.pending == ["🔧 Terminal", "🔧 `git status`"]
    assert sink.active_tools == {} and sink.tool_titles == {} and not sink.tool_detailed


def test_file_tools_show_the_path_and_mcp_tools_their_args():
    sink = _feed(
        {"sessionUpdate": "tool_call", "toolCallId": "a", "title": "Edit", "kind": "edit",
         "rawInput": {"file_path": "/w/app/x.py", "old_string": "a\nb", "new_string": "c"}},
        {"sessionUpdate": "tool_call", "toolCallId": "b", "title": "mcp__gh__get_pr", "kind": "other",
         "rawInput": {"owner": "acme", "repo": "web", "number": 7, "fields": ["a"], "extra": "x"}},
    )
    assert sink.pending == ["🔧 Edit: /w/app/x.py", "🔧 mcp__gh__get_pr: owner=acme repo=web number=7"]


def test_summary_is_not_repeated_when_the_title_says_it():
    sink = _feed({"sessionUpdate": "tool_call", "toolCallId": "a", "title": "Read /w/a.py", "kind": "read",
                  "rawInput": {"file_path": "/w/a.py"}})
    assert sink.pending == ["🔧 Read /w/a.py"]


def test_summary_is_one_line_and_truncated():
    sink = _feed({"sessionUpdate": "tool_call", "toolCallId": "a", "title": "Terminal", "kind": "execute",
                  "rawInput": {"command": "echo start\n" + "x" * 500}})
    (line,) = sink.pending
    assert "\n" not in line
    assert line.endswith("…") and len(line) <= len("🔧 Terminal: ") + 160


def test_secrets_never_reach_the_progress_lines():
    token = "ghp_" + "a" * 40
    # Built from pieces so the repo's secret scanner does not flag the dummies.
    bearer = "Bear" + "er " + "abcdef" + "123456789"
    pw = "hunter2" + "pass"
    sink = _feed(
        {"sessionUpdate": "tool_call", "toolCallId": "a", "title": "Terminal", "kind": "execute",
         "rawInput": {"command": f"GITHUB_TOKEN={token} gh pr list && curl -H 'Authorization: {bearer}' "
                                 f"https://user:{pw}@example.test/x?api_key=zzz123"}},
        {"sessionUpdate": "tool_call", "toolCallId": "b", "title": "mcp__x__login", "kind": "other",
         "rawInput": {"user": "bot", "password": pw}},
        {"sessionUpdate": "tool_call", "toolCallId": "c", "title": "Terminal", "kind": "execute",
         "rawInput": {"command": "deploy --api-key sk-unit-test-" + "b" * 40}},
    )
    text = "\n".join(sink.pending)
    for secret in (token, bearer.split()[-1], pw, "zzz123", "sk-unit-test-"):
        assert secret not in text
    assert "gh pr list" in text and "[REDACTED]" in text


def test_failed_tool_shows_its_title_and_the_error_not_the_id():
    sink = _feed(
        {"sessionUpdate": "tool_call", "toolCallId": "toolu_01ABC", "title": "`pytest -q`", "kind": "execute",
         "rawInput": {"command": "pytest -q"}},
        {"sessionUpdate": "tool_call_update", "toolCallId": "toolu_01ABC", "status": "failed",
         "content": [{"type": "content", "content": {"type": "text",
                                                     "text": "\nExit code 2\nERROR: file not found: tests/x.py"}}]},
    )
    assert sink.pending[-1] == "⚠️ tool failed: `pytest -q` — Exit code 2"
    assert "toolu_01ABC" not in "\n".join(sink.pending)
    assert sink.active_tools == {}


def test_failed_tool_error_is_redacted_and_clipped():
    sink = _feed(
        {"sessionUpdate": "tool_call", "toolCallId": "t", "title": "Fetch", "kind": "fetch", "rawInput": {}},
        {"sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "failed",
         "content": [{"type": "text", "text": "denied for token=" + "s" * 30 + " " + "y" * 400}]},
    )
    line = sink.pending[-1]
    assert line.startswith("⚠️ tool failed: Fetch — denied for token=[REDACTED]")
    assert "s" * 30 not in line and len(line) < 260


def test_failed_tool_without_content_keeps_the_old_shape():
    sink = _feed(
        {"sessionUpdate": "tool_call", "toolCallId": "t", "title": "Terminal", "kind": "execute"},
        {"sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "failed"},
    )
    assert sink.pending == ["🔧 Terminal", "⚠️ tool failed: Terminal"]


def test_text_plan_and_usage_are_unchanged():
    sink = _feed(
        {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Looking at the tests."}},
        {"sessionUpdate": "tool_call", "toolCallId": "t", "title": "Terminal", "kind": "execute",
         "rawInput": {"command": "ls"}},
        {"sessionUpdate": "plan", "entries": [{"status": "pending", "content": "fix it"}]},
        {"sessionUpdate": "usage_update", "used": 10, "size": 100},
    )
    assert sink.pending == ["Looking at the tests.", "🔧 Terminal: ls", "plan:\n- [pending] fix it"]
    assert sink.context_usage == {"used": 10, "size": 100, "cost": None}
