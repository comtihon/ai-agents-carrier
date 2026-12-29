# Carrier in Rust: architecture

The rewrite of `app/` (Python, FastAPI, LangGraph). The Python tree stays in the
branch as the behavioural reference until the Rust server passes parity; the
REST, WebSocket and MCP contracts and the MongoDB documents are unchanged, so
carrier-bridge, acp-web-proxy and existing data keep working.

## Crates

Dependencies point downwards only.

| Crate | Owns | Python it replaces |
|---|---|---|
| `carrier-server` | axum routes, MCP servers, chat, wiring (`main`) | `app/api`, `app/core/container.py`, `application/management_tools.py` |
| `carrier-dynamic` | the `dynamic` step: jobs planned by a meta-agent | `orchestration/dynamic` |
| `carrier-workflow` | definition → graph compiler, step registry, run service, scheduler, takeover, on_finish, system workflows | `yaml_graph.py` (engine half), `run_control.py`, `run_ownership.py`, `schedules.py`, `instance_takeover.py`, `on_finish.py`, `step_outputs.py`, `step_normalization.py`, `graph_layout.py`, `integration_workflows.py` |
| `carrier-steps` | built-in step types, script sandbox, approvals | `yaml_graph.py` (node half), `script_sandbox.py`, `combined_datasource.py`, `approval_service.py`, `data_artifacts.py`, `webhook_notifier.py` |
| `carrier-agents` | runtimes (local, docker, k8s, runner, pool), ACP client, runner hub, concurrency, quota, agent step | `app/steps`, `app/runtime`, `app/services`, `runners.py`, `runtime_pools.py`, `concurrency.py`, `quota_queue.py`, `usage_limits.py` |
| `carrier-integrations` | GitHub, Sentry, gbrain, Slack, Pub/Sub, LLM providers, MCP client, definition repos | `infrastructure/{github,sentry,brain,messaging,triggers,tools,integrations,git}`, `definition_repos` |
| `carrier-datasources` | data source definitions, executor, sheets, BigQuery | `infrastructure/datasources`, `sheet_compute_service.py` |
| `carrier-usage` | what was used, counted apart from the runs, and the statistics about it | none |
| `carrier-auth` | OIDC, permissions, visibility, grants, teams, login script, signed grants | `infrastructure/auth`, `application/{visibility,grants,teams,login*}.py` |
| `carrier-store` | storage ports on MongoDB, in memory and on GCS / disk | `infrastructure/persistence`, `checkpointer.py`, `datastream*.py` |
| `carrier-config` | settings and secrets | `core/config.py`, `core/secrets.py` |
| `carrier-net` | egress-guarded HTTP, secret masking | `infrastructure/net` |
| `carrier-expr` | templates and conditions | `safe_format.py`, `eval_condition` |
| `carrier-core` | models and ports, no I/O | `domain/` |
| `carrier-graph` | the durable graph engine | LangGraph |

## Rules

1. **One mechanism per concern.** Storage of a definition: `Repository<T>`. Any
   expiring claim: `LeaseStore`. Any small value: `KeyValueStore`. Any large one:
   `BlobStore`. Do not add a second.
2. **A step type is a `StepType`.** Nothing outside its module may match on a
   type name; the compiler reads `Traits`.
3. **An agent location is an `AgentRuntime`.** The agent step does not know where
   an agent runs. A future "start a model" runtime is one more implementation.
4. **No periodic jobs in code.** Housekeeping implements `MaintenanceJob` and is
   started by a system workflow (`cron` trigger → `maintenance` step). The only
   timers are the scheduler that fires `cron` triggers and the lease heartbeat
   and takeover of the engine itself.
5. **The caller is explicit.** Use cases take `&Caller`; there is no ambient user.
6. **Failures are values.** `NodeOutcome::Failed` / `SoftFailed` and
   `carrier_core::Error`, never sentinels in state. No `unwrap`, `expect`,
   `panic!` or `todo!` in production code (denied by lint).
7. **Suspend, never wait.** A step that needs a person, an agent callback or
   quota returns `NodeOutcome::Suspend`; one that has to look again later (CI
   checks, a busy lock, a free slot) returns `NodeOutcome::Again` with the time
   and its scratch. Neither step holds a task while waiting, and both survive a
   restart. (A run whose steps all sleep stays with its replica and keeps its
   lease; a suspended one is let go.) Keep deadlines in the scratch.
8. **Crates take their own typed config** in constructors; only `carrier-server`
   reads `carrier-config`.
9. **Wire compatibility is tested** against JSON taken from the Python code,
   carrier-bridge's `types.ts` / `api.ts` and acp-web-proxy's `dial.ts`.

## Chat and management tools

The tools of `/mcp/management` are the tools of the chat (`plugins/management`). Most call the REST
route in this process as their caller, so there is one set of checks. `tools.json` holds the
published names, texts, schemas and permissions; a tool that is missing there, or differs, fails a
test.

The chat (`plugins/chat`) is a loop over `Llm`, not a graph: it has one state, the list of messages,
and one place to wait, a question to the user. The thread is a document that is saved before and
after each tool call.

Its answers are streamed (`Llm::chat_stream`), one `token` event per piece. The text passes through
`carrier_net::mask::MaskedStream`, which holds back what may still become a secret. What is stored is
the whole answer, masked as one text. An answer that breaks off ends the turn with an `error` event
and is not stored; a client that goes away cancels the request to the model.

## Definitions from a repository

A change of an agent or workflow that belongs to a repository is checked completely, then pushed, then
stored (`routes/managed.rs`). A push cannot be taken back, so nothing may refuse the change after it:
a change somebody else saved meanwhile is joined with it, field by field.

## Execution

A workflow compiles to a `carrier_graph::Graph`. The engine moves tokens, one
per active branch, and commits every transition before it takes effect. The run
document (`graph_runs`) is a projection for the API; the engine's position is
the checkpoint. See the crate docs of `carrier-graph`.

Several writers share a run document, also while it executes. Each writes only the
fields it owns; the docs of `carrier_core::ports::RunStore` list the owners. Never
store back a document that was read: the engine writes its changes with
`update_changed`.
