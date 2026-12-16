# AGENTS.md: how to work in ai-agents-carrier

Rules for coding agents (Claude Code, Codex) and humans. Short and binding.
Background: `README.md` (what carrier is, for newcomers), `docs/` (the
reference: config, workflows, API; published on Read the Docs), `docs/architecture.md`
(the original MVP spec, partly historical).

## Stack

Python 3.12 only (`requires-python = ">=3.12,<3.13"`). FastAPI, LangGraph /
LangChain, Pydantic v2 + pydantic-settings, Motor/PyMongo on MongoDB, pytest
with `asyncio_mode = "auto"`. Shipped as a Docker image (`slim` and `full`
targets) and a Helm chart in `helm/`.

## Commands

```bash
docker compose up -d mongodb                    # MongoDB for the integration tests
pip install -e . pytest pytest-asyncio asgi-lifespan   # what CI installs
uvx ruff@0.17.7 check .                         # lint, rules in pyproject [tool.ruff.lint]
pytest -q --ignore=tests/integration            # unit tests (PR tier)
CARRIER_REQUIRE_MONGO=1 pytest -q               # whole suite; Mongo skips become failures
uvicorn app.main:app --reload                   # run locally
```

## Workflow

- Branch from `main` (`feat/…`, `fix/…`, `ci/…`, `docs/…`), open a PR. Never push to `main`.
- Commit messages are Conventional Commits, matching history:
  `feat(scope): …`, `fix(auth): …`, `chore: …`. Imperative, ≤72 chars subject,
  body says *why*. One logical change per commit.
- Do not edit `VERSION`, the `version` in `pyproject.toml` or `helm/values.yaml`
  image tags: the release job bumps them after every merge.
- Keep PRs focused. A bug you notice on the way gets its own commit or PR,
  and is mentioned in the PR description.

## Definition of done

1. `ruff check` clean, and the unit tests pass locally.
2. If you touched persistence, orchestration, approvals, runs or anything under
   `tests/integration`: run the whole suite against Mongo (`CARRIER_REQUIRE_MONGO=1`).
3. New behaviour has a test; a bug fix has a test that fails without the fix.
4. CI is green. Tiers (`.github/workflows/ci.yml`):
   - **`pr-gate`** (every PR): actionlint, ruff, unit tests, gitleaks, osv-scanner.
   - **`full-suite`** (push to main, PR label **`full-ci`**, manual dispatch, weekly):
     whole suite against real MongoDB with coverage, plus the release dry run
     (Helm package, both Docker images built, nothing pushed).
   - Add the `full-ci` label to any PR that touches Mongo code, the Dockerfile,
     `helm/`, dependencies or the workflows. Main runs the full tier before it
     releases, so a red there blocks the release.
5. `docs/` updated when you change config variables, API routes or behaviour users see.
   Keep `README.md` short: what carrier is, ecosystem, use cases, capabilities.
   Reference material goes in `docs/` (pages listed in `mkdocs.yml` `nav`).

## Python rules

**Typing**
- New modules start with `from __future__ import annotations` (most of `app/` does).
- Annotate all function signatures and public attributes. Use `X | None`,
  `list[str]`, `dict[str, Any]`; no `Optional`/`List`. `Any` only at real
  boundaries (raw JSON, LangGraph state dicts), never to silence a type error.
- No type checker runs in CI yet; write code that would pass `mypy` anyway.

**Layering** (`app/`)
- `api/routes/` are thin: parse, authorise, call a service, map errors to
  `HTTPException`. No business logic, no Mongo queries in routes.
- `application/` holds use cases; `domain/models/` holds Pydantic models and
  rules with no I/O; `infrastructure/` holds Mongo backends, integrations,
  auth, MCP and orchestration; `steps/` holds the workflow step executors.
- Get dependencies from the `ApplicationContainer` (`Depends(get_container)`),
  not module-level singletons. Settings come from `get_settings()` (cached).
- Register literal routes (`/types`) before parameterised ones (`/{id}`).
- Every new REST route or management/MCP tool gets a permission requirement;
  `tests/unit/test_tool_permission_gates.py` must classify any new tool.

**Pydantic and config**
- Request/response bodies and domain objects are Pydantic v2 `BaseModel`s
  (`Field(...)`, `model_dump()`, `model_validate()`); no v1 APIs.
- New settings go in `app/core/config.py` `Settings` with an env alias, a
  default and a docstring/comment, and a row in the config table in `docs/configuration.md`.

**Async and Mongo**
- Request paths are async. Never block the event loop: no `requests`, no
  sync PyMongo, no `time.sleep` in async code. Wrap unavoidable sync SDK calls
  in `anyio.to_thread.run_sync`.
- Mongo access goes through a backend class in `infrastructure/persistence/`
  behind an abstract interface (see `AgentDefinitionBackend` /
  `MongoAgentBackend`), using Motor. Convert documents to domain models at
  that boundary; don't pass raw documents upwards.
- Writes that must be idempotent use upserts with explicit filters. Create
  indexes in the backend's code (`create_index`), not by hand; data
  migrations go in `scripts/migrations/`.

**Errors and logging**
- Raise specific exceptions (`NotFoundError`, a module-level `…Error`
  subclass); catch narrowly. No bare `except:`; `except Exception` only at a
  boundary that logs and converts.
- Error messages say what failed and what to do, with the step/agent id
  (pattern: `f"[step '{step_id}'] agent '{agent_id}' …"`).
- `logger = logging.getLogger(__name__)` per module; `%s`-style args
  (`logger.info("x=%s", x)`), not f-strings. No `print` in `app/`.

**Secrets**
- Read secrets only through the settings/`app/core/secrets.py` paths
  (`SECRETS_SOURCE=env|gsm`), at time of use. Never write them to
  `os.environ`, Mongo, logs, exceptions or API responses; return only names
  and "resolved: yes/no".
- Keep the allowlists default-deny: `from_config` secrets are host-bound
  (`SECRET_HOST_BINDINGS`), keys forwarded to agents are listed in
  `AGENT_FORWARDED_CONFIG_KEYS`, and templates never see secrets
  (`TEMPLATE_ENV_ALLOWLIST`). Don't add bypasses.

## Tests

- Unit tests in `tests/` and `tests/unit/`; Mongo-backed ones in
  `tests/integration/` (they skip without Mongo locally, fail in CI's full tier).
- Plain `async def test_…` functions (`asyncio_mode = "auto"`), fixtures in
  `conftest.py`. API tests use `create_app` + `httpx.AsyncClient(ASGITransport)`
  inside `asgi_lifespan.LifespanManager`.
- Mock at the boundary: the repository (`AsyncMock(spec=MongoGraphRunRepository)`),
  the LLM (`FakeMessagesListChatModel` / `make_mock_llm`), MCP and HTTP clients.
  Use `spec=` so mocks break when the interface changes. Don't mock the code
  under test.
- Use `monkeypatch` for env and settings; never depend on a developer's `.env`.
- Test credentials are obvious dummies (`"sk-unit-test-…"`); gitleaks runs on CI.

## Security and dependencies

- No secrets, tokens, real customer data or internal URLs in code, tests,
  fixtures, logs or commit messages.
- Add a dependency only with a version range in `pyproject.toml`
  (`>=x,<y`, see existing entries) and a reason in the PR. Keep `uv.lock`
  in sync (`uv lock`) when you change dependencies.
- osv-scanner fails on new advisories. Fix by upgrading. Only add an entry to
  `osv-scanner.toml` with a reason and an expiry, and say so in the PR.

## Do not

- Disable, skip, `xfail` or delete tests to get green; don't loosen
  assertions to match new output without explaining why the old one was wrong.
- Add `# noqa`, widen ruff ignores or extend `.gitleaksignore` /
  `osv-scanner.toml` without a reason in the comment and the PR.
- Make drive-by refactors, reformat untouched files or rename across the
  codebase inside a feature PR.
- Put logic in routes, I/O in `domain/`, or Mongo calls outside `persistence/`.
- Push to `main`, force-push shared branches, merge your own PR without review,
  or create tags/releases by hand.
