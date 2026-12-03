"""Tests for the data source DAG executor.

httpx is stubbed with a fake AsyncClient so no network access is needed: each
test supplies a handler that maps (method, url) onto a JSON payload and records
every request.
"""
from __future__ import annotations

import base64

import pytest

from app.domain.models.data_source_definition import (
    DataSourceDefinition,
    validate_operations,
)
from app.infrastructure.datasources import executor as executor_module
from app.infrastructure.datasources.executor import DataSourceExecutor


def _executor(**kwargs):
    """An executor with a throw-away stream store.

    Every data source result is written to a stream and returned as a
    reference, so an executor needs somewhere to write. Tests that assert on
    records call ``execute_value``, which reads the stream back.
    """
    import tempfile

    from app.infrastructure.datasources.datastream import LocalDiskStreamStore

    kwargs.setdefault("stream_store", LocalDiskStreamStore(tempfile.mkdtemp()))
    return DataSourceExecutor(**kwargs)


# ---------------------------------------------------------------------------
# httpx stub
# ---------------------------------------------------------------------------

class FakeResponse:
    def __init__(self, payload, status_code: int = 200) -> None:
        self._payload = payload
        self.status_code = status_code

    def raise_for_status(self) -> None:
        if self.status_code >= 400:
            raise RuntimeError(f"HTTP {self.status_code}")

    def json(self):
        return self._payload


class FakeClient:
    def __init__(self, handler, calls: list[dict]) -> None:
        self._handler = handler
        self._calls = calls

    async def __aenter__(self) -> "FakeClient":
        return self

    async def __aexit__(self, *exc) -> None:
        return None

    async def request(self, method, url, params=None, headers=None, json=None):
        call = {
            "method": method,
            "url": url,
            "params": dict(params or {}),
            "headers": dict(headers or {}),
            "json": json,
        }
        self._calls.append(call)
        payload = self._handler(call)
        if isinstance(payload, FakeResponse):
            return payload
        return FakeResponse(payload)

    async def post(self, url, json=None, headers=None):
        return await self.request("POST", url, json=json, headers=headers)


@pytest.fixture
def http(monkeypatch):
    """Install the fake client; returns a recorder with a settable handler."""
    class Recorder:
        def __init__(self) -> None:
            self.calls: list[dict] = []
            self.handler = lambda call: {}

        def count(self, fragment: str) -> int:
            return sum(1 for c in self.calls if fragment in c["url"])

    recorder = Recorder()

    def _factory(*args, **kwargs):
        return FakeClient(lambda call: recorder.handler(call), recorder.calls)

    monkeypatch.setattr(executor_module.httpx, "AsyncClient", _factory)
    return recorder


def _source(**overrides) -> DataSourceDefinition:
    data = {
        "id": "api",
        "name": "API",
        "base_url": "https://api.test",
        "operations": [],
    }
    data.update(overrides)
    return DataSourceDefinition.model_validate(data)


# ---------------------------------------------------------------------------
# DAG resolution
# ---------------------------------------------------------------------------

async def test_linear_dag_passes_upstream_field_downstream(http):
    source = _source(operations=[
        {"name": "whoami", "path": "/me"},
        {"name": "profile", "path": "/users/{whoami.id}/profile"},
    ])

    def handler(call):
        if call["url"].endswith("/me"):
            return {"id": "u7"}
        return {"bio": "hello"}

    http.handler = handler
    result = await _executor().execute_value(source, "profile", {})
    assert result == {"bio": "hello"}
    assert http.calls[-1]["url"] == "https://api.test/users/u7/profile"


async def test_diamond_dag_memoises_shared_upstream(http):
    source = _source(operations=[
        {"name": "base", "path": "/base"},
        {"name": "left", "path": "/left/{base.id}"},
        {"name": "right", "path": "/right/{base.id}"},
        {"name": "merge", "path": "/merge/{left.v}/{right.v}"},
    ])

    def handler(call):
        if "/base" in call["url"]:
            return {"id": "b1"}
        if "/left" in call["url"]:
            return {"v": "L"}
        if "/right" in call["url"]:
            return {"v": "R"}
        return {"done": True}

    http.handler = handler
    result = await _executor().execute_value(source, "merge", {})
    assert result == {"done": True}
    assert http.count("/base") == 1
    assert http.calls[-1]["url"] == "https://api.test/merge/L/R"


async def test_fanout_over_array_upstream(http):
    source = _source(operations=[
        {"name": "list_repos", "path": "/repos", "mapping": "items"},
        {"name": "languages", "path": "/repos/{list_repos.name}/languages"},
    ])

    def handler(call):
        if call["url"].endswith("/repos"):
            return {"items": [{"name": "a"}, {"name": "b"}]}
        return {"Python": 100}

    http.handler = handler
    result = await _executor().execute_value(source, "languages", {})
    assert result == [
        {"name": "a", "result": {"Python": 100}},
        {"name": "b", "result": {"Python": 100}},
    ]
    assert http.count("/languages") == 2


async def test_fanout_rejects_two_array_upstreams(http):
    source = _source(operations=[
        {"name": "xs", "path": "/xs", "mapping": "items"},
        {"name": "ys", "path": "/ys", "mapping": "items"},
        {"name": "combine", "path": "/c/{xs.name}/{ys.name}"},
    ])
    http.handler = lambda call: {"items": [{"name": "a"}]}

    with pytest.raises(ValueError, match="more than one array upstream"):
        await _executor().execute_value(source, "combine", {})


async def test_unknown_operation_raises(http):
    with pytest.raises(ValueError, match="no operation 'nope'"):
        await _executor().execute_value(_source(), "nope", {})


async def test_missing_required_param_raises(http):
    source = _source(operations=[
        {"name": "op", "path": "/x/{params.owner}", "params": [{"name": "owner"}]},
    ])
    with pytest.raises(ValueError, match="missing required param"):
        await _executor().execute_value(source, "op", {})


async def test_missing_required_param_on_upstream_op_raises_before_any_call(http):
    """Required params must be validated for every op in the dependency
    closure, not just the target — so a missing upstream param fails clearly
    up front instead of surfacing as a confusing downstream error."""
    source = _source(operations=[
        {"name": "up", "path": "/up/{params.owner}", "params": [{"name": "owner"}]},
        {"name": "down", "path": "/down/{up.id}"},
    ])
    with pytest.raises(ValueError, match="Operation 'up' is missing required param.*owner"):
        await _executor().execute_value(source, "down", {})
    assert http.calls == []


async def test_loose_params_become_query_string(http):
    source = _source(operations=[
        {"name": "search", "path": "/search", "params": [
            {"name": "q"},
            {"name": "limit", "type": "number", "required": False},
        ]},
    ])
    http.handler = lambda call: {"ok": True}
    await _executor().execute_value(source, "search", {"q": "cats", "limit": 5})
    assert http.calls[0]["params"] == {"q": "cats", "limit": 5}


# ---------------------------------------------------------------------------
# Pagination
# ---------------------------------------------------------------------------

async def test_cursor_pagination_follows_cursor_path(http):
    source = _source(operations=[
        {"name": "items", "path": "/items", "mapping": "items",
         "paginate": {"type": "cursor", "param": "after", "cursor_path": "next", "max_pages": 5}},
    ])
    pages = [
        {"items": [1, 2], "next": "c1"},
        {"items": [3], "next": None},
    ]
    http.handler = lambda call: pages[0] if "after" not in call["params"] else pages[1]

    result = await _executor().execute_value(source, "items", {})
    assert result == [1, 2, 3]
    assert http.calls[1]["params"] == {"after": "c1"}


async def test_page_pagination_stops_on_empty_page(http):
    source = _source(operations=[
        {"name": "items", "path": "/items", "mapping": "items",
         "paginate": {"type": "page", "param": "page", "max_pages": 5}},
    ])
    payloads = {1: {"items": ["a"]}, 2: {"items": ["b"]}, 3: {"items": []}}
    http.handler = lambda call: payloads[call["params"]["page"]]

    result = await _executor().execute_value(source, "items", {})
    assert result == ["a", "b"]
    assert [c["params"]["page"] for c in http.calls] == [1, 2, 3]


async def test_offset_pagination_advances_by_item_count(http):
    source = _source(operations=[
        {"name": "items", "path": "/items", "mapping": "items",
         "paginate": {"type": "offset", "param": "offset", "max_pages": 5}},
    ])
    payloads = {0: {"items": ["a", "b"]}, 2: {"items": ["c"]}, 3: {"items": []}}
    http.handler = lambda call: payloads[call["params"]["offset"]]

    result = await _executor().execute_value(source, "items", {})
    assert result == ["a", "b", "c"]
    assert [c["params"]["offset"] for c in http.calls] == [0, 2, 3]


async def test_page_pagination_without_mapping_stops_via_items_path(http):
    """Without a `mapping`, a dict-shaped page never looks "empty" and
    pagination used to silently run to max_pages, returning raw page dicts.
    `items_path` fixes this for both the stop-check and concatenation."""
    source = _source(operations=[
        {"name": "items", "path": "/items",
         "paginate": {"type": "page", "param": "page", "max_pages": 5, "items_path": "data"}},
    ])
    payloads = {
        1: {"data": ["a"], "total": 3},
        2: {"data": ["b"], "total": 3},
        3: {"data": [], "total": 3},
    }
    http.handler = lambda call: payloads[call["params"]["page"]]

    result = await _executor().execute_value(source, "items", {})
    assert result == ["a", "b"]
    assert [c["params"]["page"] for c in http.calls] == [1, 2, 3]


async def test_pagination_respects_max_pages(http):
    source = _source(operations=[
        {"name": "items", "path": "/items", "mapping": "items",
         "paginate": {"type": "page", "param": "page", "max_pages": 2}},
    ])
    http.handler = lambda call: {"items": ["x"]}
    result = await _executor().execute_value(source, "items", {})
    assert result == ["x", "x"]
    assert len(http.calls) == 2


# ---------------------------------------------------------------------------
# Cache / retry
# ---------------------------------------------------------------------------

async def test_cache_hit_within_ttl_then_miss_after_expiry(http, monkeypatch):
    source = _source(
        cache={"ttl_seconds": 60},
        operations=[{"name": "op", "path": "/x"}],
    )
    http.handler = lambda call: {"v": 1}
    now = {"t": 1000.0}
    monkeypatch.setattr(executor_module.time, "monotonic", lambda: now["t"])

    ex = _executor()
    assert await ex.execute_value(source, "op", {}) == {"v": 1}
    assert await ex.execute_value(source, "op", {}) == {"v": 1}
    assert len(http.calls) == 1  # served from cache

    now["t"] += 61
    await ex.execute_value(source, "op", {})
    assert len(http.calls) == 2  # TTL expired


async def test_cache_key_includes_resolved_upstream_value(http):
    """Regression: an operation whose template binds an upstream operation's
    result must not serve one upstream value's cached response for another."""
    source = _source(
        cache={"ttl_seconds": 60},
        operations=[
            {"name": "up", "path": "/up/{params.id}", "params": [{"name": "id"}]},
            {"name": "down", "path": "/down/{up.value}"},
        ],
    )
    responses = {"A": "down-for-A", "B": "down-for-B"}

    def handler(call):
        if "/up/" in call["url"]:
            uid = call["url"].rsplit("/", 1)[-1]
            return {"value": uid}
        upstream_value = call["url"].rsplit("/", 1)[-1]
        return {"result": responses[upstream_value]}

    http.handler = handler
    ex = _executor()

    result_a = await ex.execute_value(source, "down", {"id": "A"})
    assert result_a == {"result": "down-for-A"}
    result_b = await ex.execute_value(source, "down", {"id": "B"})
    assert result_b == {"result": "down-for-B"}
    # Both up() and down() must have been called twice — once per distinct id.
    assert http.count("/up/") == 2
    assert http.count("/down/") == 2

    # Re-running with the same id as before must still hit the cache.
    await ex.execute_value(source, "down", {"id": "A"})
    assert http.count("/up/") == 2
    assert http.count("/down/") == 2


async def test_cache_disabled_by_default(http):
    source = _source(operations=[{"name": "op", "path": "/x"}])
    http.handler = lambda call: {"v": 1}
    ex = _executor()
    await ex.execute_value(source, "op", {})
    await ex.execute_value(source, "op", {})
    assert len(http.calls) == 2


async def test_retry_recovers_after_transient_failure(http, monkeypatch):
    source = _source(
        retries={"attempts": 3, "backoff": 0.0},
        operations=[{"name": "op", "path": "/x"}],
    )
    calls = {"n": 0}

    def handler(call):
        calls["n"] += 1
        if calls["n"] < 3:
            return FakeResponse({}, status_code=500)
        return {"ok": True}

    http.handler = handler
    async def _no_sleep(_delay):
        return None
    monkeypatch.setattr(executor_module.asyncio, "sleep", _no_sleep)

    assert await _executor().execute_value(source, "op", {}) == {"ok": True}
    assert calls["n"] == 3


# ---------------------------------------------------------------------------
# Auth
# ---------------------------------------------------------------------------

async def test_bearer_auth_uses_stored_token(http):
    source = _source(
        auth={"type": "bearer", "token": "sekret"},
        default_headers={"Accept": "application/json"},
        operations=[{"name": "op", "path": "/x"}],
    )
    http.handler = lambda call: {}
    await _executor().execute_value(source, "op", {})
    assert http.calls[0]["headers"] == {
        "Accept": "application/json",
        "Authorization": "Bearer sekret",
    }


async def test_basic_auth_encodes_stored_credentials(http):
    source = _source(
        auth={"type": "basic", "username": "alice", "password": "pw"},
        operations=[{"name": "op", "path": "/x"}],
    )
    http.handler = lambda call: {}
    await _executor().execute_value(source, "op", {})
    expected = base64.b64encode(b"alice:pw").decode()
    assert http.calls[0]["headers"]["Authorization"] == f"Basic {expected}"


async def test_header_auth_uses_configured_header(http):
    source = _source(
        auth={"type": "header", "header_name": "X-Api-Key", "value": "k123"},
        operations=[{"name": "op", "path": "/x"}],
    )
    http.handler = lambda call: {}
    await _executor().execute_value(source, "op", {})
    assert http.calls[0]["headers"]["X-Api-Key"] == "k123"


class _FakeTokenProvider:
    """Stand-in for the OAuth2 service token provider."""

    def __init__(self, token: str = "svc-token") -> None:
        self.token = token
        self.calls = 0
        self.identities: list[str | None] = []

    async def get_auth_header(self, identity: str | None = None) -> dict[str, str]:
        self.calls += 1
        self.identities.append(identity)
        return {"Authorization": f"Bearer {self.token}"}


@pytest.fixture
def svc_hosts(monkeypatch):
    from app.core.config import get_settings
    monkeypatch.setattr(get_settings(), "service_identity_allowed_hosts", ["api.test"])


async def test_service_identity_auth_injects_provider_token(http, svc_hosts):
    provider = _FakeTokenProvider()
    source = _source(
        auth={"type": "service_identity"},
        operations=[{"name": "op", "path": "/x"}],
    )
    http.handler = lambda call: {}
    await _executor(token_provider=provider).execute_value(source, "op", {})
    assert http.calls[0]["headers"]["Authorization"] == "Bearer svc-token"
    assert provider.calls == 1


async def test_service_identity_auth_error_propagates(http, svc_hosts):
    class FailingProvider:
        async def get_auth_header(self, identity: str | None = None):
            raise RuntimeError("service auth not configured")

    source = _source(
        auth={"type": "service_identity"},
        operations=[{"name": "op", "path": "/x"}],
    )
    http.handler = lambda call: {}
    with pytest.raises(RuntimeError, match="service auth not configured"):
        await _executor(token_provider=FailingProvider()).execute_value(source, "op", {})


# ---------------------------------------------------------------------------
# GraphQL / mapping / schema
# ---------------------------------------------------------------------------

async def test_graphql_posts_query_and_variables(http):
    source = _source(
        kind="graphql",
        base_url="https://api.test/graphql",
        operations=[{
            "name": "repo",
            "query": "query($owner:String!){ repo(owner:$owner){ name } }",
            "variables": {"owner": "{params.owner}"},
            "params": [{"name": "owner"}],
            "mapping": "data.repo.name",
        }],
    )
    http.handler = lambda call: {"data": {"repo": {"name": "langgraph"}}}

    result = await _executor().execute_value(source, "repo", {"owner": "acme"})
    assert result == "langgraph"
    call = http.calls[0]
    assert call["url"] == "https://api.test/graphql"
    assert call["json"]["variables"] == {"owner": "acme"}


async def test_mapping_extracts_with_jmespath(http):
    source = _source(operations=[
        {"name": "op", "path": "/x", "mapping": "items[].name"},
    ])
    http.handler = lambda call: {"items": [{"name": "a"}, {"name": "b"}]}
    assert await _executor().execute_value(source, "op", {}) == ["a", "b"]


async def test_response_schema_missing_required_key_raises(http):
    source = _source(operations=[
        {"name": "op", "path": "/x",
         "response_schema": {"type": "object", "required": ["id"]}},
    ])
    http.handler = lambda call: {"other": 1}
    with pytest.raises(ValueError, match="missing required key 'id'"):
        await _executor().execute_value(source, "op", {})


async def test_response_schema_wrong_property_type_raises(http):
    source = _source(operations=[
        {"name": "op", "path": "/x",
         "response_schema": {"type": "object", "properties": {"id": {"type": "number"}}}},
    ])
    http.handler = lambda call: {"id": "not-a-number"}
    with pytest.raises(ValueError, match="expected number"):
        await _executor().execute_value(source, "op", {})


async def test_response_schema_accepts_valid_payload(http):
    source = _source(operations=[
        {"name": "op", "path": "/x",
         "response_schema": {"type": "object", "required": ["id"],
                             "properties": {"id": {"type": "string"}}}},
    ])
    http.handler = lambda call: {"id": "abc"}
    assert await _executor().execute_value(source, "op", {}) == {"id": "abc"}


# ---------------------------------------------------------------------------
# Save-time validation
# ---------------------------------------------------------------------------

def test_validate_operations_rejects_cycles():
    source = _source(operations=[
        {"name": "a", "path": "/a/{b.id}"},
        {"name": "b", "path": "/b/{a.id}"},
    ])
    with pytest.raises(ValueError, match="Cyclic"):
        validate_operations(source)


def test_validate_operations_rejects_self_reference():
    source = _source(operations=[{"name": "a", "path": "/a/{a.id}"}])
    with pytest.raises(ValueError, match="references itself"):
        validate_operations(source)


def test_validate_operations_rejects_unknown_operation():
    source = _source(operations=[{"name": "a", "path": "/a/{ghost.id}"}])
    with pytest.raises(ValueError, match="unknown operation 'ghost'"):
        validate_operations(source)


def test_validate_operations_rejects_unknown_param():
    source = _source(operations=[{"name": "a", "path": "/a/{params.nope}"}])
    with pytest.raises(ValueError, match="unknown param 'nope'"):
        validate_operations(source)


def test_validate_operations_accepts_valid_dag():
    source = _source(operations=[
        {"name": "a", "path": "/a/{params.x}", "params": [{"name": "x"}]},
        {"name": "b", "path": "/b/{a.id}"},
        {"name": "c", "path": "/c/{a.id}/{b.id}"},
    ])
    validate_operations(source)  # does not raise


async def test_service_identity_auth_forwards_the_named_identity(http, svc_hosts):
    """A source may target a specific identity when several are configured."""
    provider = _FakeTokenProvider()
    source = _source(
        auth={"type": "service_identity", "identity": "crm"},
        operations=[{"name": "op", "path": "/x"}],
    )
    http.handler = lambda call: {}
    await _executor(token_provider=provider).execute_value(source, "op", {})
    assert provider.identities == ["crm"]


async def test_service_identity_auth_without_identity_defers_to_the_default(http, svc_hosts):
    provider = _FakeTokenProvider()
    source = _source(
        auth={"type": "service_identity"},
        operations=[{"name": "op", "path": "/x"}],
    )
    http.handler = lambda call: {}
    await _executor(token_provider=provider).execute_value(source, "op", {})
    assert provider.identities == [None]


# ---------------------------------------------------------------------------
# Path-template injection
#
# The executor used to substitute path placeholders with a bare str() and
# f-string the result into the URL, so a caller granted one operation could
# retarget the request anywhere on the same host — while the request still
# carried that source's credential. With per-operation grants (the `datasource`
# agent addon) that made the allow-list decorative: one granted read reached
# everything the credential could.
# ---------------------------------------------------------------------------

def _one_path_op(**op_overrides) -> DataSourceDefinition:
    op = {"name": "get", "path": "/projects/{params.id}", "params": [{"name": "id"}]}
    op.update(op_overrides)
    return _source(operations=[op])


async def test_path_traversal_is_rejected_not_encoded(http):
    """The exact escape: climb out of /projects and reach another endpoint."""
    source = _one_path_op()
    with pytest.raises(ValueError, match="path-traversal"):
        await _executor().execute_value(
            source, "get", {"id": "1/../../admin/users?role=all#"}
        )
    # Nothing was sent — the check happens while rendering, before the request.
    assert http.calls == []


async def test_every_traversal_shape_is_rejected(http):
    source = _one_path_op()
    for value in (
        "..",
        ".",
        "../admin",
        "a/../../b",
        "..\\admin",          # backslash: some servers normalise it too
        " .. ",               # padded, so a naive == comparison would miss it
        "a/./b",
    ):
        with pytest.raises(ValueError, match="path-traversal"):
            await _executor().execute_value(source, "get", {"id": value})
    assert http.calls == []


async def test_a_slash_in_a_path_param_cannot_add_a_segment(http):
    """No traversal, but still an escape: /projects/{id} must stay one segment."""
    http.handler = lambda call: {"ok": True}
    await _executor().execute_value(source := _one_path_op(), "get", {"id": "1/deliver"})
    assert http.calls[0]["url"] == "https://api.test/projects/1%2Fdeliver"
    assert source is not None


async def test_query_and_fragment_characters_cannot_escape_the_path(http):
    """`?` would start a query string and `#` would truncate the path."""
    http.handler = lambda call: {"ok": True}
    await _executor().execute_value(
        _one_path_op(), "get", {"id": "1?role=admin#x"}
    )
    assert http.calls[0]["url"] == "https://api.test/projects/1%3Frole%3Dadmin%23x"


async def test_percent_encoded_traversal_is_double_encoded_not_decoded(http):
    """`%2e%2e%2f` must not become `../` once something normalises the URL."""
    http.handler = lambda call: {"ok": True}
    await _executor().execute_value(_one_path_op(), "get", {"id": "%2e%2e%2fadmin"})
    assert http.calls[0]["url"] == "https://api.test/projects/%252e%252e%252fadmin"


async def test_an_ordinary_value_is_untouched_by_the_encoding(http):
    http.handler = lambda call: {"ok": True}
    await _executor().execute_value(_one_path_op(), "get", {"id": "abc-123_4.json"})
    assert http.calls[0]["url"] == "https://api.test/projects/abc-123_4.json"


async def test_literal_slashes_in_the_template_survive(http):
    """Only substituted values are encoded; the template's own structure is not."""
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "get",
        "path": "/a/b/{params.id}/c/d",
        "params": [{"name": "id"}],
    }])
    await _executor().execute_value(source, "get", {"id": "x y"})
    assert http.calls[0]["url"] == "https://api.test/a/b/x%20y/c/d"


async def test_a_whole_path_placeholder_is_encoded_too(http):
    """An operation whose entire path is caller-supplied is exactly the case
    that must not skip encoding, so the native-type shortcut does not apply."""
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "get", "path": "{params.p}", "params": [{"name": "p"}],
    }])
    await _executor().execute_value(source, "get", {"p": "admin/users"})
    assert http.calls[0]["url"] == "https://api.test/admin%2Fusers"


async def test_an_upstream_value_in_a_path_is_encoded_as_well(http):
    """Traversal via an upstream response, not a caller param."""
    source = _source(operations=[
        {"name": "whoami", "path": "/me"},
        {"name": "profile", "path": "/users/{whoami.id}/profile"},
    ])
    http.handler = lambda call: (
        {"id": "a b/c"} if call["url"].endswith("/me") else {"ok": True}
    )
    await _executor().execute_value(source, "profile", {})
    assert http.calls[-1]["url"] == "https://api.test/users/a%20b%2Fc/profile"


async def test_a_missing_path_value_still_renders_empty(http):
    """Pre-existing behaviour: an unresolvable ref becomes empty, not "None"."""
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "get", "path": "/x/{params.id}", "params": [
            {"name": "id", "required": False},
        ],
    }])
    await _executor().execute_value(source, "get", {})
    assert http.calls[0]["url"] == "https://api.test/x/"


async def test_query_string_params_are_still_encoded_by_httpx_not_here(http):
    """A param that reaches the query string is httpx's to encode — it must not
    be double-encoded on the way there."""
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[
        {"name": "search", "path": "/search", "params": [{"name": "q"}]},
    ])
    await _executor().execute_value(source, "search", {"q": "a&b=c/d"})
    assert http.calls[0]["params"] == {"q": "a&b=c/d"}


# ---------------------------------------------------------------------------
# Param type coercion against ParamSpec
# ---------------------------------------------------------------------------

async def test_a_numeric_string_becomes_a_number(http):
    """ParamSpec.type was advisory; the workflow-step caller passes rendered
    state straight through, so "5" reached a `number` param unchanged."""
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "search", "path": "/s", "params": [
            {"name": "limit", "type": "number"},
            {"name": "ratio", "type": "number"},
        ],
    }])
    await _executor().execute_value(source, "search", {"limit": "5", "ratio": "1.5"})
    assert http.calls[0]["params"] == {"limit": 5, "ratio": 1.5}


async def test_a_boolean_string_becomes_a_boolean(http):
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "search", "path": "/s", "params": [
            {"name": "deep", "type": "boolean"},
            {"name": "terse", "type": "boolean"},
        ],
    }])
    await _executor().execute_value(source, "search", {"deep": "TRUE", "terse": "no"})
    assert http.calls[0]["params"] == {"deep": True, "terse": False}


async def test_a_value_that_cannot_be_the_declared_type_is_refused(http):
    source = _source(operations=[{
        "name": "search", "path": "/s", "params": [{"name": "limit", "type": "number"}],
    }])
    with pytest.raises(ValueError, match="declared number"):
        await _executor().execute_value(source, "search", {"limit": "many"})
    assert http.calls == []


async def test_a_boolean_is_not_silently_accepted_as_a_number(http):
    """bool is an int in Python, so True would otherwise arrive as 1."""
    source = _source(operations=[{
        "name": "search", "path": "/s", "params": [{"name": "limit", "type": "number"}],
    }])
    with pytest.raises(ValueError, match="declared number but got a boolean"):
        await _executor().execute_value(source, "search", {"limit": True})


async def test_string_array_and_object_params_are_left_alone(http):
    """Coercion is limited to the two types with an unambiguous parse."""
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "create", "method": "POST", "path": "/c", "params": [
            {"name": "name", "type": "string"},
            {"name": "tags", "type": "array"},
            {"name": "body", "type": "object"},
        ],
    }])
    await _executor().execute_value(
        source, "create", {"name": "7", "tags": ["a"], "body": {"k": 1}}
    )
    assert http.calls[0]["json"] == {"name": "7", "tags": ["a"], "body": {"k": 1}}


async def test_coercion_applies_across_the_dependency_closure(http):
    """`params` is one flat dict shared by every op in the closure."""
    http.handler = lambda call: (
        {"id": "u1"} if "/me" in call["url"] else {"ok": True}
    )
    source = _source(operations=[
        {"name": "whoami", "path": "/me", "params": [
            {"name": "limit", "type": "number"},
        ]},
        {"name": "profile", "path": "/users/{whoami.id}"},
    ])
    await _executor().execute_value(source, "profile", {"limit": "3"})
    assert http.calls[0]["params"] == {"limit": 3}


async def test_a_none_value_is_not_coerced_so_optional_stays_optional(http):
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "search", "path": "/s", "params": [
            {"name": "limit", "type": "number", "required": False},
        ],
    }])
    await _executor().execute_value(source, "search", {"limit": None})
    assert http.calls[0]["params"] == {}


# ---------------------------------------------------------------------------
# Declared query-string arguments (OperationDefinition.query_params)
# ---------------------------------------------------------------------------

async def test_query_params_are_sent_on_a_get(http):
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "read", "path": "/values/{params.range}",
        "query_params": {"valueRenderOption": "{params.render}"},
        "params": [{"name": "range"}, {"name": "render", "required": False}],
    }])
    await _executor().execute_value(source, "read", {"range": "A1:B2", "render": "FORMULA"})
    assert http.calls[0]["params"] == {"valueRenderOption": "FORMULA"}


async def test_query_params_reach_the_query_string_of_a_write_not_the_body(http):
    """The whole reason the field exists: a loose param would land in the body."""
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "write", "method": "PUT", "path": "/values/{params.range}",
        "query_params": {"valueInputOption": "{params.value_input_option}"},
        "params": [
            {"name": "range"},
            {"name": "value_input_option", "required": False},
            {"name": "values", "type": "array"},
        ],
    }])
    await _executor().execute_value(source, "write", {
        "range": "A1", "value_input_option": "RAW", "values": [["x"]],
    })
    call = http.calls[0]
    assert call["method"] == "PUT"
    assert call["params"] == {"valueInputOption": "RAW"}
    # `values` is the only param left over, so it — and only it — is the body.
    assert call["json"] == {"values": [["x"]]}


async def test_an_unresolved_query_param_is_dropped_rather_than_sent_empty(http):
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "read", "path": "/values",
        "query_params": {"valueRenderOption": "{params.render}", "fields": "a,b"},
        "params": [{"name": "render", "required": False}],
    }])
    await _executor().execute_value(source, "read", {})
    assert http.calls[0]["params"] == {"fields": "a,b"}


async def test_a_query_param_ref_counts_as_declared_and_is_not_repeated(http):
    """A param consumed by query_params must not also be sent as a loose one."""
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "read", "path": "/values",
        "query_params": {"pageSize": "{params.limit}"},
        "params": [{"name": "limit", "type": "number"}],
    }])
    await _executor().execute_value(source, "read", {"limit": 5})
    # A whole-value placeholder keeps the native type, as everywhere else.
    assert http.calls[0]["params"] == {"pageSize": 5}


# ---------------------------------------------------------------------------
# Declared param defaults
# ---------------------------------------------------------------------------

async def test_a_declared_default_fills_a_param_the_caller_omitted(http):
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "append", "method": "POST", "path": "/append",
        "query_params": {"valueInputOption": "{params.value_input_option}"},
        "params": [{
            "name": "value_input_option", "required": False, "default": "RAW",
        }],
    }])
    await _executor().execute_value(source, "append", {})
    assert http.calls[0]["params"] == {"valueInputOption": "RAW"}


async def test_a_caller_value_beats_the_declared_default(http):
    http.handler = lambda call: {"ok": True}
    source = _source(operations=[{
        "name": "append", "method": "POST", "path": "/append",
        "query_params": {"valueInputOption": "{params.value_input_option}"},
        "params": [{
            "name": "value_input_option", "required": False, "default": "RAW",
        }],
    }])
    await _executor().execute_value(source, "append", {"value_input_option": "USER_ENTERED"})
    assert http.calls[0]["params"] == {"valueInputOption": "USER_ENTERED"}


# ---------------------------------------------------------------------------
# Per-operation retry policy
# ---------------------------------------------------------------------------

async def test_an_operation_retry_override_beats_the_source_policy(http):
    """An append is not idempotent — one attempt, whatever the source says."""
    def handler(call):
        return FakeResponse({}, status_code=500)

    http.handler = handler
    source = _source(
        retries={"attempts": 3, "backoff": 0},
        operations=[
            {"name": "append", "method": "POST", "path": "/append",
             "retries": {"attempts": 1}},
            {"name": "read", "path": "/read"},
        ],
    )
    executor = _executor()
    with pytest.raises(Exception):
        await executor.execute_value(source, "append", {})
    assert http.count("/append") == 1

    # The source policy still applies to an operation that does not override.
    http.calls.clear()
    with pytest.raises(Exception):
        await executor.execute_value(source, "read", {})
    assert http.count("/read") == 3


# ---------------------------------------------------------------------------
# `google` auth
# ---------------------------------------------------------------------------

async def test_google_auth_sends_the_impersonated_bearer_token(http, monkeypatch):
    """Nothing real is minted: the provider is stubbed, as it always must be."""
    from app.infrastructure.auth import google_token_provider

    minted: list[tuple[str, list[str]]] = []

    def _fake_mint(subject, scopes):
        minted.append((subject, list(scopes)))
        return "impersonated-token", 3600.0

    google_token_provider.reset_token_cache()
    monkeypatch.setattr(google_token_provider, "_mint_token", _fake_mint)
    monkeypatch.setattr(
        google_token_provider,
        "configured_subject",
        lambda settings=None: "copilot@example.iam.gserviceaccount.com",
    )
    monkeypatch.setattr(
        google_token_provider,
        "configured_scopes",
        lambda settings=None: ["https://www.googleapis.com/auth/spreadsheets"],
    )

    http.handler = lambda call: {"ok": True}
    source = _source(
        base_url="https://sheets.googleapis.com",
        auth={"type": "google", "scopes": ["https://www.googleapis.com/auth/spreadsheets"]},
        operations=[{"name": "read", "path": "/v4/spreadsheets/x"}],
    )
    await _executor().execute_value(source, "read", {})
    assert http.calls[0]["headers"]["Authorization"] == "Bearer impersonated-token"
    assert minted == [(
        "copilot@example.iam.gserviceaccount.com",
        ["https://www.googleapis.com/auth/spreadsheets"],
    )]

    # Second call reuses the cached token — a ~1h token must not be re-minted
    # once per outbound request.
    await _executor().execute_value(source, "read", {})
    assert len(minted) == 1
    google_token_provider.reset_token_cache()


async def test_google_auth_ignores_a_foreign_impersonate_subject(http, monkeypatch):
    """A stored value pointing elsewhere must not reach generateAccessToken."""
    from app.infrastructure.auth import google_token_provider

    minted: list[tuple[str, list[str]]] = []
    google_token_provider.reset_token_cache()
    monkeypatch.setattr(
        google_token_provider,
        "_mint_token",
        lambda subject, scopes: (minted.append((subject, list(scopes))), ("t", 3600.0))[1],
    )
    monkeypatch.setattr(
        google_token_provider, "configured_subject", lambda settings=None: "allowed@example.iam.gserviceaccount.com",
    )
    monkeypatch.setattr(
        google_token_provider, "configured_scopes", lambda settings=None: ["scope-a"],
    )

    http.handler = lambda call: {"ok": True}
    source = _source(
        base_url="https://sheets.googleapis.com",
        auth={
            "type": "google",
            "impersonate_subject": "someone-else@example.iam.gserviceaccount.com",
            "scopes": ["scope-a"],
        },
        operations=[{"name": "read", "path": "/x"}],
    )
    await _executor().execute_value(source, "read", {})
    assert minted == [("allowed@example.iam.gserviceaccount.com", ["scope-a"])]
    google_token_provider.reset_token_cache()


async def test_google_auth_drops_a_scope_outside_the_deployment_allow_list(http, monkeypatch):
    from app.infrastructure.auth import google_token_provider

    minted: list[list[str]] = []
    google_token_provider.reset_token_cache()
    monkeypatch.setattr(
        google_token_provider,
        "_mint_token",
        lambda subject, scopes: (minted.append(list(scopes)), ("t", 3600.0))[1],
    )
    monkeypatch.setattr(
        google_token_provider, "configured_subject", lambda settings=None: "allowed@example.iam.gserviceaccount.com",
    )
    monkeypatch.setattr(
        google_token_provider,
        "configured_scopes",
        lambda settings=None: ["https://www.googleapis.com/auth/spreadsheets"],
    )

    http.handler = lambda call: {"ok": True}
    source = _source(
        base_url="https://sheets.googleapis.com",
        auth={
            "type": "google",
            "scopes": [
                "https://www.googleapis.com/auth/spreadsheets",
                "https://www.googleapis.com/auth/cloud-platform",
            ],
        },
        operations=[{"name": "read", "path": "/x"}],
    )
    await _executor().execute_value(source, "read", {})
    assert minted == [["https://www.googleapis.com/auth/spreadsheets"]]
    google_token_provider.reset_token_cache()


async def test_service_identity_token_refused_for_foreign_host(http, monkeypatch):
    from app.core.config import get_settings
    from app.infrastructure.net.egress import EgressBlockedError
    monkeypatch.setattr(get_settings(), "service_identity_allowed_hosts", ["airteam.cloud"])
    provider = _FakeTokenProvider()
    source = _source(
        auth={"type": "service_identity"},
        operations=[{"name": "op", "path": "/x"}],
    )
    http.handler = lambda call: {}
    with pytest.raises(EgressBlockedError):
        await _executor(token_provider=provider).execute_value(source, "op", {})
    assert provider.calls == 0
    assert http.calls == []


async def test_google_token_refused_for_non_google_host(http, monkeypatch):
    from app.infrastructure.auth import google_token_provider
    from app.infrastructure.net.egress import EgressBlockedError
    minted = []
    google_token_provider.reset_token_cache()
    monkeypatch.setattr(google_token_provider, "_mint_token",
                        lambda subject, scopes: (minted.append(1), ("t", 3600.0))[1])
    source = _source(auth={"type": "google"}, operations=[{"name": "op", "path": "/x"}])
    http.handler = lambda call: {}
    with pytest.raises(EgressBlockedError):
        await _executor().execute_value(source, "op", {})
    assert minted == [] and http.calls == []
