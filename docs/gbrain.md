# Shared memory (gbrain)

Optional. Agents can read from, and when allowed write to, the company's shared
memory — a [gbrain](https://github.com/garrytan/gbrain) MCP server. Carrier
never hands an agent the gbrain credential: agents call carrier's own
`/mcp/brain` endpoint with a short-lived grant, and carrier calls gbrain.

gbrain is configured by the deployment (`GBRAIN_*` below) and/or in the UI
(Administration → gbrain; see
[Integration settings: deployment vs UI](configuration.md#integration-settings-deployment-vs-ui)).
Until either configures it the feature is off: `/mcp/brain` answers 404, no
agent is offered the tools, and nothing errors. Saving or removing a UI
override takes effect without a restart.

## Access levels

Every agent and every workflow has a `brain_access` field — `"none"`
(default), `"read"` or `"write"` — on the REST payloads (`/api/v1/agents`,
`/api/v1/workflows`), the management MCP and chat tools. An agent step gets the
**lower** of the two (none < read < write): a workflow cannot give an agent
more than the agent was cleared for, and an agent cleared to write cannot
write from a workflow that only allows reading. Any unknown value counts as
`none`. A PUT that omits `brain_access` keeps the stored value.

| Agent \ Workflow | none | read | write |
|---|---|---|---|
| **none** | – | – | – |
| **read** | – | read | read |
| **write** | – | read | write |

## How agents reach it

When a step starts and its effective access is `read` or `write`, carrier
adds an MCP server named `brain` to the agent's servers:

- URL: this backend's `/mcp/brain` (`AGENT_CALLBACK_URL`/`BASE_URL` for pod
  agents, `BASE_URL` for [runners](acp-agents.md));
- bearer: a signed per-run grant (`brg1.…`) that names the run, agent,
  workflow, the workflow's team, the access level and any extra write
  prefixes. It expires after `BRAIN_GRANT_TTL_SECONDS` and cannot be revoked
  earlier, so the TTL is the revocation window. With
  [agent identity](deployment.md#zero-secret-deployment) on, the grant is also
  bound to the step's pod or runner key.

Carrier also appends a short *Shared company memory* section to the system
prompt that explains the tools. Nothing is added — silently — when the
effective access is `none`; with a level but no gbrain configured, or no
signing key, the step runs without the tools and carrier logs a warning.

`/mcp/brain` accepts nothing but a valid grant. It exposes seven curated tools,
which call gbrain with the backend's own `GBRAIN_API_KEY`:

| Tool | gbrain tool | Access |
|---|---|---|
| `brain_search(query, limit)` | `search` | read |
| `brain_query(query, limit)` | `query` | read |
| `brain_get_page(slug)` | `get_page` | read |
| `brain_recall(entity, query, question, limit)` | `recall` | read |
| `brain_list_pages(slug_prefix, type, limit)` | `list_pages` | read |
| `brain_put_page(slug, content, reason, expected_revision)` | `put_page` | write |
| `brain_remember(fact, entity, kind)` | `remember` | write |

A read grant does not even list the write tools.

## Writes

- `brain_put_page` slugs are forced under the write namespace
  (`GBRAIN_WRITE_NAMESPACE`, or the UI's; default `carrier`): `notes/x`
  becomes `carrier/notes/x`. `..`, absolute slugs and empty segments are
  rejected.
- **Extra write prefixes.** A workflow may list `brain_write_prefixes` (for
  example `kb/initiatives/`). Only prefixes in the operator allowlist
  `GBRAIN_WRITE_PREFIXES_ALLOWED` reach the grant, and only for `write`
  grants. A slug starting with one of them is written as given, not under the
  namespace. A prefix needs at least two segments (`kb/` alone is refused);
  one removed from the allowlist later stops working for grants already
  issued.
- Every write is marked `content_origin: inferred` and carries provenance
  `carrier run=<run> workflow=<workflow> agent=<agent>`. Every write is
  logged.

## The chat

The [chat](chat.md) of the web UI has the five read tools of the table above once gbrain is
configured, for everybody with the `read` permission. It uses the brain of the team of whoever
chats if that team has one, else the global brain, and it never writes. A super admin can leave the
group `gbrain` out of the tools of a team or a user.

## Team brains

A team can have a gbrain of its own — typically a separate gbrain *source*
reached with a token whose write source is that team's (a gbrain token reads
several sources but writes one). A workflow's agents use its team's brain when
the team has one, else the global brain: the per-run grant carries the
workflow's team, so `/mcp/brain` calls the same brain the agent was told
about, with that brain's write namespace.

A team's brain is configured like the global one: its UI override
(Administration → gbrain → team), else its entry in `GBRAIN_TEAMS` (keyed by
team id or exact team name). A team with neither uses the global brain.

```bash
GBRAIN_TEAMS='{"platform": {"url": "http://gbrain:3131/mcp", "api_key": "<token writing source platform>"},
               "payments": {"url": "http://gbrain:3131/mcp", "api_key": "<token writing source payments>"}}'
```

`GET /api/v1/integrations/gbrain/brains` lists the configured brains a caller
can reach, each with its status (a super admin: all; anyone else: the global
one and their own team's; never a URL or key). carrier-bridge shows them as
one brain icon (green: all ok, half red: some down, red: all down).

## UI settings

Super admins only. Per brain: URL, tool prefix, write namespace, timeout and
the API key (KMS ciphertext or a Secret Manager reference; never shown).

| Route | What |
|---|---|
| `GET/PUT/DELETE /api/v1/integrations/gbrain` | the global brain's override |
| `GET/PUT/DELETE /api/v1/integrations/gbrain/teams/{team_id}` | a team's override |
| `GET /api/v1/integrations/gbrain/brains` | brains the caller can reach, with status |
| `GET /api/v1/integrations/gbrain/server-jobs`, `PUT …/server-jobs/{job}` | [server-wide jobs](#server-wide-jobs) and the brains they are enabled for |

A URL may use `http` only for a host in `EGRESS_ALLOWED_INTERNAL_HOSTS`
(typically the in-cluster service, `gbrain.gbrain.svc.cluster.local`) and
`https` otherwise; it may carry no credentials, query or fragment; and every
request to it goes through the egress guard, so the UI cannot point carrier at
an internal host the operator did not allow. The stored URL is checked again
on every load against the current allowlist. `GBRAIN_WRITE_PREFIXES_ALLOWED`
and the grant signing key stay deployment-only.

## Health

`GET /health/brain` (unauthenticated, always 200) returns
`{"status": "not_configured" | "unavailable" | "ok", "detail": string | null}`.
It probes gbrain's `get_brain_health` (falling back to listing tools), cached
for 30 s, and never reveals the URL or key. `/health` is unchanged.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `GBRAIN_URL` | unset | gbrain MCP streamable-http endpoint; unset = off unless configured in the UI |
| `GBRAIN_API_KEY` | unset | gbrain bearer (`gbrain auth create <name> --scopes read,write`); secret, never forwarded to agents |
| `GBRAIN_TOOL_PREFIX` | `""` | prepended to every upstream tool name; set it only when `GBRAIN_URL` is a gateway that prefixes gbrain's tools (e.g. `gbrain_`) |
| `GBRAIN_WRITE_NAMESPACE` | `carrier` | slug namespace for agent writes |
| `GBRAIN_TIMEOUT_SECONDS` | `15` | per-call timeout |
| `GBRAIN_MAINTENANCE_TIMEOUT_SECONDS` | `90` | per-call timeout of the gbrain workflow steps; gbrain works on one maintenance slice for up to ~60 s |
| `GBRAIN_TEAMS` | `{}` | team brains: JSON object keyed by team id or exact team name, each `{"url", "api_key", "tool_prefix", "write_namespace", "timeout_seconds", "auth", "wake_secret"}` (`url` required; `auth`: client credentials, see below); secret, never forwarded to agents |
| `GBRAIN_WRITE_PREFIXES_ALLOWED` | empty | comma-separated slug prefixes workflows may grant with `brain_write_prefixes`, e.g. `kb/initiatives/` |
| `BRAIN_GRANT_SIGNING_KEY` | falls back to the datasource grant key | signs `/mcp/brain` grants; secret |
| `BRAIN_GRANT_TTL_SECONDS` | `86400` | grant lifetime (= revocation window) |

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
| `gbrain_events` (trigger) | `brain?`, `types: [...]`, `poll_interval_s: 60`, `start_from: latest\|earliest`, `output_key: gbrain_event` | Polls `list_events` every `poll_interval_s` (5 at least; checked by the workflow `system-gbrain-events` every 15 s); each event starts one run with `trigger_message_id = "gbrain:" + idempotency_key`, so an event never starts the same workflow twice. A new trigger starts at the outbox's end (`latest`) unless told `earliest`. |
| `gbrain_maintenance` | `brain?`, `phase`, `source_id?`, `max_items?`, `max_usd_per_batch?`, `max_usd?`, `max_batches: 50`, `until_done: true`, `dry_run?`, `output_key?` | Loops `run_maintenance` until gbrain says `done`, resuming from each `next_cursor`; waits out `maintenance_busy` (`retry_after_ms`, capped). Each batch carries an idempotency key from the run, step and cursor, so a resumed run does not redo a batch. Output: `{ok, phase, done, batches, cursor, stats, spent_usd, stopped, brain}`. |
| `gbrain_call` | `brain?`, `operation`, `arguments`, `output_key?` | One operation from the allowlist (`GBRAIN_CALL_OPERATIONS`; default: `list_maintenance_phases`, `run_maintenance`, `plan_maintenance`, `submit_maintenance_result`, `list_events` and read operations). An argument that is exactly one placeholder passes the object (`result: "{item_result}"`). Output: `{ok, operation, result, brain}`. |
| `gbrain_next_item` | `items: "{plan.result.items}"`, `max_usd?`, `output_key?` | Loop head of an agentic phase: the next planned item per visit, `None` when done or when the next item's `max_usd` would exceed the budget. |

`brain` defaults to the workflow's team brain, else the global one; it may be
`global` or the workflow's own team id, never another team's — except through
`server`, for [server-wide phases](#server-wide-jobs). Every step accepts
`ignore_errors`.

**Agentic phases** (synthesize, patterns, drift, enrich_thin) are
`gbrain_call plan_maintenance` → `gbrain_next_item` → an agent step per item
→ `gbrain_call submit_maintenance_result` → back to the next item. The agent
step's `brain_write_prefixes: "{item.slug_prefixes}"` narrows that visit's
brain grant to the item's prefixes (each still inside
`GBRAIN_WRITE_PREFIXES_ALLOWED`; a prefix *inside* an allowlisted one counts),
and gbrain validates and writes the submitted result itself. In a workflow of
this integration the agent step may name its brain, `brain: "{plan.brain}"`:
its `/mcp/brain` grant is then for the brain the items were planned for.

**Default workflows.** When a brain is first connected (global or a team's),
the [gbrain pack](integration-packs.md) is created for it, every workflow
switched off: per brain what gbrain limits to the brain's own source, and once
per gbrain server what concerns the whole server. See
`graphs/integrations/gbrain/README.md` for what each does and why it is static
or agentic.

### Server-wide jobs

Several brains may be sources of **one gbrain server**. Many maintenance phases
do the same work whichever of them asks: there is one ingest queue, one
checkout, one set of chunks without embedding. carrier runs such a phase once
per server, and only for brains it is **enabled for**.

| Job | Phases | What it does |
|---|---|---|
| `sync` | `sync` | updates the server's one checkout (`sync.repo_path`) and imports what changed |
| `ingest` | `ingest` | writes received captures as pages |
| `embed` | `embed` | embeds every chunk without embedding |
| `facts` | `facts_drain` | absorbs the queue of facts work |
| `lint` | `lint`, `backlinks` | checks and repairs the pages of the checkout |
| `synthesize` | `synthesize` | agents write pages from the server's transcripts, **into the brain the job runs for** |
| `drift` | `drift` | agents check takes of all sources; the report goes to the source `default` |
| `maintenance` | `fence_repair`, `content_repair`, `unindexed_files`, `resolve_symbol_edges`, `recompute_emotional_weight`, `grade_takes`, `edge_contradictions`, `claim_conflicts`, `synthesize_people`, `standing_questions`, `ideas`, `chronicle`, `conversation_facts_backfill`, `skillopt`, `learning_derive`, `purge`, `bookkeeping_gc`, and any phase carrier does not know | the other phases that go over all sources |

Limited to the brain's own source, and so not in this list: `extract`,
`extract_facts`, `extract_atoms`, `synthesize_concepts`, `consolidate`,
`propose_takes`, `calibration_profile`, `orphans`, `schema-suggest`,
`patterns`, `enrich_thin`. The classification follows gbrain's code
(`crates/integrations/src/gbrain/jobs.rs`); `needs_source` of
`list_maintenance_phases` says something else.

**Enabled for brains.** Super admins only:

- `GET /api/v1/integrations/gbrain/server-jobs` →
  `{jobs: [{key, name, description, phases, brains}], servers: [{server, brains: [{id, name}]}]}`.
  `brains` of a job are the ids (`global` or a team id) it is enabled for;
  `servers` shows which brains carrier takes to be on one server. A brain whose
  settings cannot be used at the moment is on no server there, but still listed
  in the jobs it is enabled for.
- `PUT /api/v1/integrations/gbrain/server-jobs/{job}` with
  `{"brains": ["<id>", …]}`, all brains the job is enabled for, on every
  server; the answer is that of the GET. `[]`: it runs nowhere. The job is
  switched off for every brain not in the list, also for one that cannot be
  used at the moment or was removed and may come back. 400 names unknown
  brains, 404 is an unknown job.

The setting only allows: whether something runs still depends on a workflow
that is switched on. It applies to **every** `gbrain_maintenance` step and to
`gbrain_call` of `run_maintenance`, `plan_maintenance` and
`submit_maintenance_result`, also in copies and edited workflows. A step that
may not run ends well, with `{ok: true, skipped: true, reason}`.

*Default.* A brain that is alone on its server has every job enabled. When a
second one joins a server, it gets none, and of brains that appear on a server
together none does: which one runs a job decides whose credential pays and, for
`synthesize`, which brain the pages go to. carrier decides this once, when it
first sees the brain; a brain that already has a workflow switched on keeps
the jobs of its phases (this is what an upgrade goes by). A brain that gets no
job because it shares its server is named in a warning in the log. While the
settings of any configured brain cannot be used (the key service does not
answer, or its address is no longer allowed), carrier decides nothing, since
that brain may be on the same server: it logs which brain it waits for, new
brains run no server-wide job yet, and it looks again at the next opportunity.
A PUT works meanwhile.

**`brain: server`** in a step or a `gbrain_events` trigger is a brain on the
server of the workflow's own brain that the job is enabled for: the own one if
it is, else the global one, else the first by id. With none, the step is
skipped and the trigger does not poll. A trigger sees only events of sources
its brain's credential covers; the schedules of the default workflows catch
the others.

**Once.** For each server and phase carrier makes sure that

- *no two runs work at the same time.* A second one is skipped with the reason;
  one that an event started first waits, up to half an hour, because the other
  run may have passed what the event is about. The agentic phases are held from
  the plan until the run ends. A run that died, was cancelled or was deleted
  holds nothing back.
- *no two runs serve the same time.* The same schedule expression at the same
  scheduled time, or the same gbrain event, is served by one run, whichever
  workflow, copy, brain or replica it comes from; carrier remembers it for 7
  days. A run that fails before gbrain did any work for it, for example because
  its credential was refused, leaves the time to runs that come later. Once a
  batch is done, or when it is unknown what became of one (no answer from gbrain,
  connection lost, HTTP 429 or 5xx), a failed run keeps its time: retry that
  run. Different schedules that meet at one time both run, one after the other
  or one of them skipped.

A run started by a person is bound to the first rule only. A `dry_run` does not
use up a time.

**What this cannot do.**

- gbrain cannot limit a server-wide phase to some sources. While `embed` or
  `maintenance` is enabled for *one* brain of a server, it also works on pages
  of the others, on that brain's credential. To keep a brain out altogether,
  give it a gbrain server of its own, or enable the job for no brain.
- Two brains are on one server when host, port and path of their URLs are the
  same (case, default ports, a trailing dot or slash do not matter; `localhost`
  is `127.0.0.1` and `::1`). Another DNS name, an IP address, a proxy or a
  gateway in front of the same gbrain is **not** recognised, and server-wide
  jobs then run once per address: configure all brains of a server with the
  same URL. The GET shows how carrier sees it.
- Work that runs longer than a day without a call to gbrain loses its turn.
- gbrain itself, or another carrier, may run the same phases.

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

The housekeeping workflow `system-gbrain-events` looks every 15 s for triggers
whose `poll_interval_s` has passed; switched off, triggers react to wake pushes
only. Each trigger is claimed while it is read, so exactly one replica polls it.
The cursor is saved after every event; a poll repeated after a replica died
resumes from it, and `trigger_message_id` dedups whatever it repeats. A wake
push polls the triggers of its brain at once.

## Example: an agent that uses the brain

An agent cleared to write, in a workflow that allows writing and one extra
prefix:

```yaml
# agent
id: triager
default_runtime: docker
image: ghcr.io/comtihon/pi-cloud-agent:latest
brain_access: write
agent_input:
  system_prompt: |
    Triage the incoming bug. Before you investigate, search the shared memory
    for this service and error. When you find the cause, record it.
```

```yaml
# workflow
id: sentry-triage
brain_access: write
brain_write_prefixes: [kb/incidents/]     # must be in GBRAIN_WRITE_PREFIXES_ALLOWED
steps:
  - id: triage
    type: claude-agent
    agent_id: triager
    input_mapping: {event: request}
    output_key: triage
```

At run time the agent sees the `brain` MCP server and, for example:

1. calls `brain_search(query="checkout-service NullPointerException")` and
   `brain_get_page(slug="carrier/incidents/checkout-npe")` to find what is
   already known;
2. after fixing the cause, calls `brain_put_page(slug="kb/incidents/checkout-npe",
   content="…", reason="root cause found")` — written as given, because the
   prefix is allowed — and `brain_remember(fact="checkout-service needs
   PAYMENT_TIMEOUT ≥ 30s", entity="checkout-service")`;
3. a slug outside the allowed prefixes, e.g. `notes/today`, is stored as
   `carrier/notes/today`.

With the workflow at `brain_access: read`, the same agent gets only the five
read tools.
