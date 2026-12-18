# Shared memory (gbrain)

Optional. Agents can read from, and when allowed write to, the company's shared
memory — a gbrain MCP server. It is configured by the deployment
(`GBRAIN_*` below) and/or in the UI (Administration → gbrain; see [Integration settings: deployment vs UI](configuration.md#integration-settings-deployment-vs-ui)). Until either configures it the feature is
off: `/mcp/brain` answers 404, no agent is offered the tools, and nothing
errors. Saving or removing a UI override takes effect without a restart.

**UI-entered settings.** URL, tool prefix, write namespace, timeout and the API
key (KMS ciphertext or a Secret Manager reference; never shown). A URL may use
`http` only for a host in `EGRESS_ALLOWED_INTERNAL_HOSTS` (typically the
in-cluster service, `gbrain.gbrain.svc.cluster.local`) and `https` otherwise; it
may carry no credentials, query or fragment; and every request to it goes
through the egress guard, so the UI cannot point carrier at an internal host
the operator did not allow. The stored URL is checked again on every load
against the current allowlist. `GBRAIN_WRITE_PREFIXES_ALLOWED` and the grant
signing key stay deployment-only.

**Access.** Every agent and every workflow has a `brain_access` field —
`"none"` (default), `"read"` or `"write"` — on the REST payloads
(`/api/v1/agents`, `/api/v1/workflows`), the management MCP and chat tools.
An agent step gets the **lower** of the two (none < read < write). A PUT that
omits `brain_access` keeps the stored value.

**How agents reach it.** At spawn time an agent with effective access gets an
MCP server entry named `brain` pointing at this backend's `/mcp/brain`
(`AGENT_CALLBACK_URL`/`BASE_URL` for pod agents, `BASE_URL` for runners), with a
signed, per-run grant (`brg1.…`) as its bearer, plus a short system-prompt
section. `/mcp/brain` accepts nothing but a valid grant. It exposes seven
curated tools, which call gbrain with the backend's own `GBRAIN_API_KEY`
(never forwarded to agents):

| Tool | gbrain tool | Access |
|---|---|---|
| `brain_search(query, limit)` | `search` | read |
| `brain_query(query, limit)` | `query` | read |
| `brain_get_page(slug)` | `get_page` | read |
| `brain_recall(entity, query, question, limit)` | `recall` | read |
| `brain_list_pages(slug_prefix, type, limit)` | `list_pages` | read |
| `brain_put_page(slug, content, reason, expected_revision)` | `put_page` | write |
| `brain_remember(fact, entity, kind)` | `remember` | write |

Writes are forced under the write namespace (`GBRAIN_WRITE_NAMESPACE/`, or the UI's) (`..`, absolute slugs and
empty segments are rejected), marked `content_origin: inferred`, and carry
provenance `carrier run=<run> workflow=<workflow> agent=<agent>`. Every write
is logged.

**Health.** `GET /health/brain` (unauthenticated, always 200) returns
`{"status": "not_configured" | "unavailable" | "ok", "detail": string | null}`.
It probes gbrain's `get_brain_health` (falling back to listing tools), cached
for 30 s, and never reveals the URL or key. `/health` is unchanged.

| Variable | Default | Meaning |
|---|---|---|
| `GBRAIN_URL` | unset | gbrain MCP streamable-http endpoint; unset = off unless configured in the UI |
| `GBRAIN_API_KEY` | unset | gbrain bearer (`gbrain auth create <name> --scopes read,write`); secret |
| `GBRAIN_TOOL_PREFIX` | `""` | `gbrain_` only when `GBRAIN_URL` is the Airteam MCP gateway |
| `GBRAIN_WRITE_NAMESPACE` | `carrier` | slug namespace for agent writes |
| `GBRAIN_TIMEOUT_SECONDS` | `15` | per-call timeout |
| `GBRAIN_MAINTENANCE_TIMEOUT_SECONDS` | `90` | per-call timeout of the gbrain workflow steps; gbrain works on one maintenance slice for up to ~60 s |
| `BRAIN_GRANT_SIGNING_KEY` | falls back to the datasource grant key | signs `/mcp/brain` grants; secret |
| `BRAIN_GRANT_TTL_SECONDS` | `86400` | grant lifetime (= revocation window) |

**Team brains.** A team can have a gbrain of its own — typically a separate
gbrain *source* reached with a token whose write source is that team's (a
gbrain grant reads several sources but writes one). A workflow's agents use
its team's brain when the team has one, else the brain above: the per-run
grant carries the workflow's team, so `/mcp/brain` calls the same brain the
agent was told about. A team's brain is configured like the global one —
its UI override (Administration → gbrain → team), else its entry in
`GBRAIN_TEAMS` — and a team with neither uses the global brain.
`GET /api/v1/integrations/gbrain/brains` lists the configured brains a caller
can reach (a super admin: all; anyone else: the global one and their team's)
with their status; carrier-bridge shows them as one brain icon (green: all
ok, half red: some down, red: all down).

| Variable | Default | Meaning |
|---|---|---|
| `GBRAIN_TEAMS` | `{}` | JSON object keyed by team id or exact team name, each `{"url", "api_key", "tool_prefix", "write_namespace", "timeout_seconds"}` like `GBRAIN_*` (`url` required); secret, never forwarded to agents |

```bash
GBRAIN_TEAMS='{"Personal": {"url": "http://gbrain:3131/mcp", "api_key": "<token writing source default>"},
               "SupplyCommander": {"url": "http://gbrain:3131/mcp", "api_key": "<token writing source game>"}}'
```

Agent callback grants (see *Agent identity* below):

| Variable | Default | Meaning |
|---|---|---|
| `CALLBACK_GRANT_SIGNING_KEY` | falls back to the datasource grant key | signs agent callback grants; secret |
| `CALLBACK_GRANT_TTL_SECONDS` | `86400` | callback grant lifetime |
| `AGENT_CALLBACK_GRANT_REQUIRED` | `false` | refuse agent callbacks without a valid grant |

Example (in-cluster gbrain, called directly, so no prefix):

```bash
GBRAIN_URL=http://gbrain.gbrain.svc.cluster.local:3131/mcp
GBRAIN_API_KEY=<gbrain bearer>
```

In Helm: `gbrain.url` / `gbrain.toolPrefix` / `gbrain.writeNamespace`, and
`GBRAIN_API_KEY` / `BRAIN_GRANT_SIGNING_KEY` under `secrets` with
`optional: true` (see `helm/values.yaml`).

## Executor mode: carrier runs gbrain's maintenance

gbrain (airteam fork) can hand its background work to an external executor
(`jobs.executor = external`): it then starts no minion worker, supervisor or
autopilot, refuses `submit_job` / `submit_agent` with `executor_external`, and
writes its internal work signals (source changed, ingest received, facts
pending, embedding backlog, GitHub webhook) to an outbox. carrier is that
executor. carrier owns the workflows, their schedules and triggers, and turns
them on and off; gbrain stays the brain plus its MCP API, and keeps protecting
its own data with its cycle locks whoever calls.

**Workflow nodes.** Offered (`GET /api/v1/step-types`) and accepted on save only
while the workflow's team has an active gbrain brain, and only to users who
may modify the integration (super admins). A workflow using them is an
*integration workflow* (`integration: gbrain`): it and every copy of it are
visible to integration admins only.

| Step type | Fields | What it does |
|---|---|---|
| `gbrain_events` (trigger) | `brain?`, `types: [...]`, `poll_interval_s: 60`, `start_from: latest\|earliest`, `output_key: gbrain_event` | Polls `list_events` every `poll_interval_s` on an interval schedule of its own (`gbrain_events:<workflow>:<step>`, its cursor in the schedule's state); each event starts one run with `trigger_message_id = "gbrain:" + idempotency_key`, so an event never starts the same workflow twice. A new trigger starts at the outbox's end (`latest`) unless told `earliest`. |
| `gbrain_maintenance` | `brain?`, `phase`, `source_id?`, `max_items?`, `max_usd_per_batch?`, `max_usd?`, `max_batches: 50`, `until_done: true`, `dry_run?`, `output_key?` | Loops `run_maintenance` until gbrain says `done`, resuming from each `next_cursor`; waits out `maintenance_busy` (`retry_after_ms`, capped). Each batch carries an idempotency key from the run, step and cursor, so a resumed run does not redo a batch. Output: `{ok, phase, done, batches, cursor, stats, spent_usd, stopped, brain}`. |
| `gbrain_call` | `brain?`, `operation`, `arguments`, `output_key?` | One operation from the allowlist (`GBRAIN_CALL_OPERATIONS`; default: `list_maintenance_phases`, `run_maintenance`, `plan_maintenance`, `submit_maintenance_result`, `list_events` and read operations). An argument that is exactly one placeholder passes the object (`result: "{item_result}"`). Output: `{ok, operation, result, brain}`. |
| `gbrain_next_item` | `items: "{plan.result.items}"`, `max_usd?`, `output_key?` | Loop head of an agentic phase: the next planned item per visit, `None` when done or when the next item's `max_usd` would exceed the budget. |

`brain` defaults to the workflow's team brain, else the global one; it may be
`global` or the workflow's own team id, never another team's. Every step
accepts `ignore_errors`.

**Agentic phases** (synthesize, patterns, drift, enrich_thin) are
`gbrain_call plan_maintenance` → `gbrain_next_item` → an agent step per item
→ `gbrain_call submit_maintenance_result` → back to the next item. The agent
step's `brain_write_prefixes: "{item.slug_prefixes}"` narrows that visit's
brain grant to the item's prefixes (each still inside
`GBRAIN_WRITE_PREFIXES_ALLOWED`; a prefix *inside* an allowlisted one counts),
and gbrain validates and writes the submitted result itself.

**Default workflows.** When a brain is first connected (global or a team's),
the [gbrain pack](integration-packs.md) is created for it, every workflow
switched off: sync on change, embedding backfill, facts, lint/integrity, the
daily pass and the four dream phases. See `graphs/integrations/gbrain/README.md`
for what each does and why it is static or agentic.

### Setting up the executor credential

carrier calls gbrain as an OAuth client with `client_credentials` instead of
the static key; the static `api_key` keeps working for brains not switched over.

1. In gbrain (`jobs.executor = external`), create a client with grant profile
   `executor`: scopes `read` and `executor` (add `write` only if agentic
   results need it), an explicit `allowed_operations` snapshot, bound to the
   brain's source(s). Note its client id, secret and token endpoint.
2. Configure it in carrier, per brain:
   - UI: Administration → gbrain (or the team) → Authentication:
     `auth: {type: client_credentials, token_url, client_id, scope, client_secret}`
     on `PUT /api/v1/integrations/gbrain[/teams/{id}]`. The secret is stored as
     KMS ciphertext bound to the token endpoint's host, or as a Secret Manager
     reference (host-bound by `SECRET_HOST_BINDINGS`); it is never returned
     (`auth.client_secret: "encrypted" | "secret_ref" | "deployment" | null`).
     A UI-entered token URL obeys the same egress rules as the gbrain URL.
   - Deployment: `GBRAIN_TOKEN_URL`, `GBRAIN_CLIENT_ID`, `GBRAIN_CLIENT_SECRET`
     (`GBRAIN_TOKEN_SCOPE`, `GBRAIN_TOKEN_AUTH_METHOD`), or in a `GBRAIN_TEAMS`
     entry `"auth": {"type": "client_credentials", "token_url", "client_id",
     "client_secret", "scope"}`.
3. Tokens are cached until 30 s before they expire; a token gbrain refuses
   (401) is dropped and the call retried once with a fresh one.

Each brain's client keeps its HTTP connections alive (up to 8, idle for at
most 120 s) and reuses them for every call, instead of opening one per MCP
request: frequent trigger polls would otherwise exhaust a NAT gateway's ports.

Every call carrier makes for a run — gbrain steps and the agents' `/mcp/brain`
bridge alike — carries `X-Carrier-Run-Id: <run id>`, which gbrain records in
its audit log. Agents keep their per-run brain grants; they never see the
executor credential.

### Wake push

gbrain may push `POST /api/v1/integrations/gbrain/wake` when it writes to its
outbox, so triggers poll now instead of at their next interval. The push
carries no work and needs no user token; it is authenticated instead:

- `X-Gbrain-Timestamp` (Unix seconds), `X-Gbrain-Nonce`, and
  `X-Gbrain-Signature` = hex HMAC-SHA256 over `ts.nonce.body`, keyed with the
  brain's wake secret (`GBRAIN_WAKE_SECRET`, a `GBRAIN_TEAMS` entry's
  `wake_secret`, or the UI's `wake_secret`);
- refused when the timestamp is more than 300 s off or the nonce was seen
  before (nonces kept in Mongo `gbrain_wake_nonces`);
- body `{brain_id: "global" | <team id>, cursor_hint}`; the answer is
  `202 {accepted, brain_id, triggers}`.

Without a wake secret every push is refused and triggers just poll.

### One poll per trigger across replicas

Each `gbrain_events` step owns an `interval` schedule in carrier's distributed
schedules (see [Deployment](deployment.md)), created, retimed, switched on/off
and removed with its workflow, so each poll is claimed by exactly one replica.
The cursor is saved after every event; a poll re-run after a replica died
resumes from it, and `trigger_message_id` dedups whatever it repeats. The
schedule fires even when late (`misfire: catch_up_once`) and is not capped by
the runs it starts (`max_pending: 0`). A wake push moves the next fire of that
brain's trigger schedules (those that polled it before) to now
(`ScheduleService.fire_soon`); fires in flight
are left alone.
