# Carrier in Rust: architecture

Carrier 2 is a rewrite of a Python application (FastAPI, LangGraph), whose last
state is the tag `v1.2.300`. The REST, WebSocket and MCP contracts and the MongoDB
documents are unchanged, so carrier-bridge, acp-web-proxy and existing data keep
working.

## Crates

Dependencies point downwards only.

| Crate | Owns |
|---|---|
| `carrier-server` | axum routes, MCP servers, chat, wiring (`main`) |
| `carrier-dynamic` | the `dynamic` step: jobs planned by a meta-agent |
| `carrier-workflow` | definition → graph compiler, step registry, run service, scheduler, takeover, on_finish, system workflows |
| `carrier-steps` | built-in step types, script sandbox, approvals |
| `carrier-agents` | runtimes (local, docker, k8s, runner, pool), ACP client, runner hub, concurrency, quota, agent step |
| `carrier-integrations` | GitHub, Sentry, gbrain, Slack, Pub/Sub, LLM providers, MCP client, definition repos |
| `carrier-datasources` | data source definitions, executor, sheets, BigQuery |
| `carrier-usage` | what was used, counted apart from the runs, and the statistics about it |
| `carrier-chat` | development chat sessions: transcript, plan, live changes; of carrier it needs only `carrier-core`; `plugins/chat_sessions` of the server connects it with agents and routes |
| `carrier-auth` | OIDC, permissions, visibility, grants, teams, login script, signed grants |
| `carrier-store` | storage ports on MongoDB, in memory and on GCS / disk |
| `carrier-config` | settings and secrets |
| `carrier-net` | egress-guarded HTTP, secret masking |
| `carrier-expr` | templates and conditions |
| `carrier-core` | models and ports, no I/O |
| `carrier-graph` | the durable graph engine |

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
9. **Wire compatibility is tested** against JSON recorded from the Python version,
   carrier-bridge's `types.ts` / `api.ts` and acp-web-proxy's `dial.ts`.

## Chat and management tools

The tools of `/mcp/management` are the tools of the chat (`plugins/management`). Most call the REST
route in this process as their caller, so there is one set of checks. `tools.json` holds the
published names, texts, schemas and permissions; a tool that is missing there, or differs, fails a
test.

The chat (`plugins/chat`) is a loop over `Llm`, not a graph: it has one state, the list of messages,
and one place to wait, a question to the user. The thread is a document that is saved before and
after each tool call. Whoever shows the turn is a `Listener` of the loop: `stream.rs` for a client of `/chat`
that reads events while it waits, `assistant/` for a session.

`plugins/chat/assistant` makes the assistant an agent of `carrier-chat`, beside the agents on machines;
`plugins/chat_sessions/answerers.rs` chooses by the session. An agent on a machine outlives carrier, and its proxy
repeats what was not stored. The assistant ends with carrier, so the thread keeps, in the same write as the messages,
what the session was told and has not acknowledged (`Progress`), and another process repeats that under the same
numbers. What a tool did is told only after that write. While a session waits for an answer of its user nobody
follows it.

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
