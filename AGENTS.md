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
linux/amd64) and a Helm chart in `helm/`. Python remains in the script sandbox
(`crates/steps/src/sandbox/*.py`), in scripts for CI and migrations (`scripts/`),
in tools of the tests and in the example client (`client/`).

Carrier was a Python application before 2.0.0; its last state is the tag
`v1.2.300`.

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
- Do not edit `VERSION` or the image tags in `helm/values.yaml`: the release job
  bumps them after every merge.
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
     Linux (MongoDB, script sandbox, login scripts, the workflows of `examples/`,
     a real acp-web-proxy), the contract with carrier-bridge
     (`crates/server/tests/bridge`), ruff, gitleaks, osv-scanner, docs.
   - **`full-suite`** (push to main, PR label **`full-ci`**, manual dispatch, weekly):
     scripts and agents on real Docker and on a kind cluster
     (`scripts/ci/runtimes_*.sh`), plus the release dry run (Helm package, both
     Docker images built, nothing pushed).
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
`carrier-datasources`, `carrier-workflow`, `carrier-dynamic`, `carrier-usage`,
`carrier-chat`, which may use no crate of carrier but `carrier-core`); and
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

**A new example.** A file in `examples/workflows/` needs a section in
`docs/examples.md` and a test in `crates/server/tests/it/examples/` that runs it
to its end.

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
