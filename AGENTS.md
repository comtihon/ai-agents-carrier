# AGENTS.md: how to work in ai-agents-carrier

Rules for coding agents (Claude Code, Codex) and humans. Short and binding.
Background: `README.md` (what carrier is, for newcomers), `docs/` (the
reference: config, workflows, API; published on Read the Docs),
`docs/rust-architecture.md` (crates, rules and execution; read it before you
change code).

## Stack

Rust, one cargo workspace in `crates/`; the program is `carrier` (crate
`carrier-server`). tokio, axum, serde, the MongoDB driver, kube, bollard. The
compiler version of a release is the one in the `Dockerfile` (`FROM rust:…`),
which CI reads from there. Shipped as a Docker image (`slim` and `full` targets,
linux/amd64) and a Helm chart in `helm/`. Python remains in three places: the
script sandbox (`crates/steps/src/sandbox/*.py`), scripts for CI and migrations
(`scripts/`) and the example client (`client/`).

The Python application in `app/` with `tests/` is what the Rust code was written
from. It is the reference for behaviour until it is removed: do not add features
to it. Rules for it are at the end, under [Python tree](#python-tree).

## Commands

```bash
docker compose up -d mongodb                    # MongoDB, for the server and its tests
cargo run -p carrier-server -- serve            # run locally; reads .env
cargo run -p carrier-server -- check            # what is wrong with configuration and stored workflows
cargo test -p <crate>                           # tests of one crate
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
CARRIER_REQUIRE_MONGO=1 CARRIER_TEST_MONGO_URI=mongodb://127.0.0.1:27017 \
  cargo test --workspace --locked               # everything; without MongoDB its tests skip, or fail with REQUIRE
uvx ruff@0.17.7 check .                         # Python files
uvx --with-requirements docs/requirements.txt mkdocs build --strict   # docs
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

1. `cargo fmt`, clippy without warnings, and the tests of the crates you touched
   pass locally (`ruff check` for Python files).
2. If you touched `carrier-store`, `carrier-workflow`, runs or approvals: run the
   whole workspace against MongoDB (`CARRIER_REQUIRE_MONGO=1`).
3. New behaviour has a test; a bug fix has a test that fails without the fix.
4. CI is green. Tiers (`.github/workflows/ci.yml`):
   - **`pr-gate`** (every PR): actionlint, rustfmt, clippy, all Rust tests on
     Linux (MongoDB, script sandbox, login scripts, a real acp-web-proxy), the
     contract with carrier-bridge (`crates/server/tests/bridge`), ruff, Python
     unit tests, gitleaks, osv-scanner, docs.
   - **`full-suite`** (push to main, PR label **`full-ci`**, manual dispatch, weekly):
     the Python suite against real MongoDB, scripts and agents on real Docker and
     on a kind cluster (`scripts/ci/runtimes_*.sh`), plus the release dry run
     (Helm package, both Docker images built, nothing pushed).
   - Add the `full-ci` label to any PR that touches the Docker or Kubernetes
     code, the Dockerfile, `helm/`, dependencies or the workflows. Main runs the full tier before it
     releases, so a red there blocks the release.
   - **`staging`** (push to staging, after the full tier): images and chart
     `X.Y.Z-staging.N`, not a release.
5. `docs/` updated when you change config variables, API routes or behaviour users see.
   Keep `README.md` short: what carrier is, ecosystem, use cases, capabilities.
   Reference material goes in `docs/` (pages listed in `mkdocs.yml` `nav`).

## Rust rules

**Layering.** Dependencies point downwards only: `carrier-core` (models and
ports, no I/O) and the libraries `carrier-expr`, `carrier-graph`, `carrier-net`;
then `carrier-store`, `carrier-auth`, `carrier-config`; then the features
(`carrier-steps`, `carrier-agents`, `carrier-integrations`,
`carrier-datasources`, `carrier-workflow`, `carrier-dynamic`, `carrier-usage`); and
`carrier-server`, which wires them. A feature crate takes its own typed
configuration; only `carrier-server` reads `carrier-config`.

**Ports.** What a crate needs from outside is a trait in `carrier_core::ports`.
Storage has four: `Repository<T>` for definitions, `LeaseStore` for claims that
expire, `KeyValueStore` for small values, `BlobStore` for large ones. Do not add
another, and no MongoDB calls outside `carrier-store`. Every implementation
passes the same conformance tests.

**A new node.** Implement `StepType` (`carrier_core::step`) in its own module of
the crate it belongs to, with a typed configuration: `build` refuses a wrong step
when it is saved. Say what the engine must know in `Traits`; nothing outside the
module may compare a type's name. The node returns a `NodeOutcome`: waiting for a
person, a callback or quota is `Suspend`, looking again later is `Again`; it
never sleeps or holds a task. Register it where its crate registers the others,
and add it to `docs/nodes.md`.

**A new place for agents.** Implement `AgentRuntime` (`carrier_core::ports`); for
an agent server that is started per task, implement `AgentHost` in
`carrier-agents` instead. The agent step does not learn about it.

**No loops for periodic work.** Implement `MaintenanceJob` and start it from a
system workflow (`cron` trigger → `maintenance` step) in
`crates/workflow/src/packs/system/`. People can then see it, change its interval
and switch it off.

**Routes** (`crates/server/src/{routes,plugins}`) parse, call a use case and
return; no business logic. Use cases take `&Caller`. Every route and MCP tool has a
permission; the inventory tests fail for one that is not listed.

**Errors.** `carrier_core::Error`, whose variant decides the HTTP status. No
`unwrap`, `expect`, `panic!` or `todo!` outside tests (lint). Messages say what
failed and what to do, with the id of the step or agent.

**Settings.** Declare them in `crates/config/src/settings/` with variable, default
and comment, and add a row to `docs/configuration.md`.

**Secrets.** Wrap them in `Secret`, resolve them at time of use, and never write
them to logs, errors, documents or answers. Allowlists stay default-deny:
secrets are bound to hosts, what agents may receive is listed, and an address a
user entered is only requested through the guarded client of `carrier-net`.

**Style.** Comments state constraints the code cannot show, briefly. Files stay
under about 500 lines.

## Tests

- Unit tests sit next to the code (`tests.rs` or `mod tests`); tests of a whole
  crate in `tests/`. The server's (`crates/server/tests/it`) start the real
  program with everything outside replaced.
- Replace the ports, not the code under test. In-memory stores are in
  `carrier-store`.
- Tests against MongoDB skip without `CARRIER_TEST_MONGO_URI`; with
  `CARRIER_REQUIRE_MONGO=1` they fail instead. A test that must run in CI but
  cannot run everywhere goes through `scripts/ci/run_tests.sh`, which fails when
  it did not run.
- `#[ignore]` is for tests that need another program (acp-web-proxy) and for
  helper processes; CI starts the former by name.
- Tests are fast: no sleeps; use tokio's paused clock.
- Test credentials are obvious dummies (`"sk-unit-test-…"`); gitleaks runs on CI.

## Security and dependencies

- No secrets, tokens, real customer data or internal URLs in code, tests,
  fixtures, logs or commit messages.
- Add a crate to `[workspace.dependencies]` in `Cargo.toml` with the features it
  needs and a reason in the PR, and commit `Cargo.lock`; everything is built with
  `--locked`.
- osv-scanner reads every lock file and fails on new advisories, also on crates
  that are only unmaintained. Fix by upgrading. Only add an entry to
  `osv-scanner.toml` with a reason and an expiry, and say so in the PR.

## Do not

- Disable, skip, ignore or delete tests to get green; don't loosen
  assertions to match new output without explaining why the old one was wrong.
- Add `#[allow]` or `# noqa`, widen lint settings or extend `.gitleaksignore` /
  `osv-scanner.toml` without a reason in the comment and the PR.
- Make drive-by refactors, reformat untouched files or rename across the
  codebase inside a feature PR.
- Put logic in routes, I/O in `carrier-core`, or MongoDB calls outside `carrier-store`.
- Push to `main`, force-push shared branches, merge your own PR without review,
  or create tags/releases by hand.

## Python tree

For fixes in `app/` and `tests/` while they exist. Install with
`pip install -e . pytest pytest-asyncio asgi-lifespan`, test with
`pytest -q --ignore=tests/integration` (with MongoDB:
`CARRIER_REQUIRE_MONGO=1 pytest -q`).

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

**Tests**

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
