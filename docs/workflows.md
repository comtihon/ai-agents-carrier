# Workflows

## Workflow definitions

Workflows are YAML files in `graphs/` (or the path set by `GRAPH_DEFINITIONS_PATH`). They are loaded at startup and can also be managed via the REST API (`GET/POST/PUT/DELETE /api/v1/workflows`).  
Workflows can be stored in MongoDB if the backend is configured.

```yaml
id: my-workflow
name: My Workflow
description: "..."
steps:
  - id: step-one
    type: llm
    ...
  - id: step-two
    type: human_approval
    ...
```

Steps run sequentially. Each step can be skipped with `when: <state-key>` — the step is skipped if `state[key]` is falsy.

### Run status and outcome

`GET /api/v1/workflows/runs/{id}` (and the run list) answers per run:

| field | values |
|---|---|
| `status` | `running`, `waiting_approval`, `waiting_agent`, `completed`, `failed`, `cancelled`, `rejected` |
| `outcome` | `succeeded` (completed, no failed step), `completed_with_errors` (completed, but at least one step failed and was carried past with `ignore_errors`), `failed`, `cancelled`, `rejected`; `null` while the run is not finished |
| `failed_steps` | ids of the steps whose status is `failed` |

`status` keeps its meaning (`completed` = the graph ran to its end), so
clients that poll for a terminal status are unaffected; read `outcome` to tell
a clean success from a run that carried failures.

Each entry of `steps` has `status`: `pending` (never reached), `running`,
`waiting_clarification`, `waiting_approval`, `finished`, `skipped`, `failed`,
plus `error` (failed steps) and `status_reason`: why a step failed (its
error) or was skipped (`skipped: when 'x' was falsy`); `null` for a clean
finish. A step that ran but stored nothing is never `finished` with a hidden
failure: a captured error (`ignore_errors` on agent, `sentry`, `slack`,
`pubsub_publish` steps, and an `http_call` that got no answer) marks it
`failed`.

A step without `output_key` stores its result under its step id (as `sentry`,
`http_call`, `pubsub_publish` and `slack` document); that key is now always
declared in the run state, so the step's output is kept and later steps can
read `{step_id.…}` (it used to be dropped, leaving a `null` output).

## Step types

> **Removed: `llm_structured`.** It ran a whole tool-calling loop inside one
> graph node, so nothing in it was checkpointed: a restart mid-loop replayed
> every tool call from scratch. Use `langgraph-agent` / `claude-agent` for
> tool-using work — its `output_mapping` replaces the `output` schema — or a
> plain `llm` step when one call is enough. A workflow still carrying an
> `llm_structured` step fails to load with a message naming the step.

### `llm` — single LLM call

One-shot call, no tool loop. Result stored as a string.

```yaml
- id: plan
  type: llm
  system_prompt: "You are a planning assistant."
  user_template: "Context: {context}"
  output_key: plan
```

### `mcp` — call an MCP tool directly

```yaml
- id: fetch_board
  type: mcp
  tool: miro_get_board
  tool_input:
    board_id: "{board_id}"
  output_key: board_data
```

### `human_approval` — pause for human review

Pauses the run (`status: waiting_approval`). Resume via `POST /api/v1/workflows/runs/{id}/approve` or `/reject`. The `approved` and `reject_reason` keys are written to state automatically.

```yaml
- id: approve
  type: human_approval
  interrupt_payload:
    plan: "{plan}"
  notify:                               # optional — send an HTTP notification
    url: "https://hooks.example.com/approval"
    auth:
      type: bearer                      # bearer | basic (optional)
      token: "my-token"
    payload:
      text: "Approval needed: {plan}"
      approve_url: "{approve_url}"      # auto-injected callback URL
      reject_url: "{reject_url}"        # auto-injected callback URL
```

Callback endpoints (no auth required — the UUID is the secret):

```
POST /api/v1/callbacks/{run_id}/approve
POST /api/v1/callbacks/{run_id}/reject   body: {"reason": "..."}
```

### `execute` — run code via OpenHands

```yaml
- id: implement
  type: execute
  when: approved
  repo_template: "{repo}"
  instructions_template: "Implement {ticket_id} per the plan:\n{plan}"
  output_key: implementation
```

### `http_call` — outbound HTTP request

```yaml
- id: create_ticket
  type: http_call
  url: "https://api.example.com/issues"
  method: POST
  headers:
    Authorization: "Bearer {token}"
  body:
    title: "{request}"
  output_key: ticket
```

### `pubsub_publish` — publish a Pub/Sub message

```yaml
- id: notify
  type: pubsub_publish
  topic: "service.modelapi.prediction"   # short name -> projects/<PUBSUB_PROJECT_ID>/topics/<name>;
                                         #   a full projects/<p>/topics/<t> path works too
  project_id: engineering-368717         # optional — overrides PUBSUB_PROJECT_ID for short names
  data:                                  # dict/list (JSON-encoded) or string; {state} templated
    projectId: "{event.projectId}"
    artifactUrl: "{result.artifact_url}"
  attributes:                            # optional string attributes; {state} templated
    source: agent
    agentStatus: "{result.status}"
  timeout_seconds: 30                    # optional, default 30
  output_key: published                  # -> {message_id, topic}
```

Publishing is **closed by default**: the resolved topic must match a glob in
`PUBSUB_PUBLISH_ALLOWED_TOPICS` (checked against both the full path and the short
name), and an empty setting fails every `pubsub_publish` step. The service
account needs `roles/pubsub.publisher` on the topic. Errors fail the step; set
`ignore_errors: true` to capture them under `output_key` instead.

### `slack` — post to / read from a chat provider

One step type for every chat provider: `provider` names an implementation
registered in `app.infrastructure.messaging` (`slack` today), so a second
provider is a new `MessagingProvider` subclass plus a registry entry rather
than a new step type.

```yaml
- id: read_commands            # action: post | reply | history | thread | dm | delete
  type: slack
  action: history
  channel: "C0123456789"
  oldest: "{window_start_ts}"  # history only — lower time bound
  limit: 200                   # history only
  output_key: slack_messages
  ignore_errors: true          # capture the error under output_key instead
                               #   of failing the run

- id: confirm
  type: slack
  action: reply
  channel: "C0123456789"
  items: overrides.confirmations   # state path to a list of {thread_id, text}
  skip_if_replied: true            # read the thread first; do not post a reply
                                   #   whose text is already there
  output_key: confirmed

- id: warn_owner
  type: slack
  action: dm
  user_id: "{owner_slack_id}"      # the DM channel is opened for you
  text: "{board_warning}"
  unfurl: false                    # post/reply/dm — link & media previews for
                                   #   URLs in the text; off by default
  output_key: dm
```

There is **no token field**. The provider reads `SLACK_BOT_TOKEN` from the
deployment's settings, so a credential never lives in a workflow definition, a
data source or step config — and provider errors are scrubbed of it before they
can reach run state.

`post`/`reply`/`dm`/`delete` write `{message_id, channel}` (a batch `reply`
writes `{posted, skipped, posted_count, skipped_count}`); `history`/`thread`
write a list of `{id, channel, text, author, thread_id}`, which the Slack
provider augments with its own `ts`/`user`/`thread_ts` names so scripts written
against the Slack Web API keep working.

### `workflow` — spawn a child workflow

```yaml
- id: spawn_child
  type: workflow
  workflow_id: another-workflow
  input_template: "{request}"
  output_key: child_result
```

### `langgraph-agent` / `claude-agent` — autonomous agent step

Spawns a registered agent, sends the task, suspends until the agent calls back with its result. The runtime decides *where* the agent runs — `local` (child process of the backend), `docker` (container) or `k8s` (Helm release) — not *what* it is: all three run [pi-cloud-agent](https://github.com/comtihon/pi-cloud-agent) and speak the same HTTP protocol.

```yaml
- id: researcher
  type: langgraph-agent          # or claude-agent
  agent_id: my-researcher        # must exist in /api/v1/agents
  runtime_override: docker       # local | docker | k8s (defaults to agent's default_runtime)
  image: myregistry/my-agent:1.0 # Docker image override
  output_key: agent_result       # stores the agent's text result
  compression_level: full        # none | lite | full | ultra — caveman-compress the agent's responses
  env_vars:                      # additional env vars forwarded to the container
    - name: GOOGLE_APPLICATION_CREDENTIALS_JSON
      from_config: GOOGLE_APPLICATION_CREDENTIALS_JSON   # from backend config
    - name: MY_VAR
      value: custom-value        # literal value
  github_repositories:           # optional — narrow GitHub App tokens (broker MCP and
    - my-org/my-repo             #   AGENT_TOOLS {"github_app": true} env) to these repos
  user_template: |                # optional — the agent's task, {key}-templated from state;
    Fix {sentry_issue.short_id}   #   replaces the run's request (default: the request
                                 #   plus every state key as a section)
  output_mapping:                # map individual agent output keys → state keys (optional);
    result: agent_result         #   every key here is required (see success_criteria)
  success_criteria:              # optional — checked without an LLM (see below)
    required: [result]
  ignore_errors: true            # optional — on failure store {error, ok: false} under
                                 #   output_key (default: the step id) and continue
```

With `user_template` the rendered text is the agent's whole task: the run's
`request` and the rest of state stay out of the prompt unless `input_mapping`
names them.

**Model and reasoning effort per step (ACP agents).** An ACP agent's session
options can be chosen per step, without touching the agent's own default:

```yaml
- id: model
  type: claude-agent
  agent_id: airteam-box-codex      # an ACP agent (codex-acp on a runner)
  model: gpt-6-sol                 # session/set_config_option model
  reasoning_effort: "{mode[effort]}"   # templates render from state: chosen at runtime
  acp_config_options:              # any other configId the adapter offers
    fast-mode: "off"
```

They are laid over the agent's `agent_input.acp_config_options` (the step wins
per configId) and set with `session/set_config_option` on the new session
before its first prompt, and again when a parked session is reloaded. A value
that renders empty is dropped, so the agent's default applies. The ids are the
adapter's: codex-acp offers `model`, `reasoning_effort`, `mode`,
`collaboration_mode` and `fast-mode`, and lists the accepted values in the
`configOptions` of its `session/new` reply. An adapter that refuses an option
fails the step before any prompt. Setting these on an agent that is not ACP
fails the step.

**Step outcome.** Carrier decides whether an agent step succeeded without any
LLM first; the meta-LLM (below) only adds its verdict when it is enabled and
configured. The step **fails** when:

- the agent could not be spawned, its runner stayed offline, the ACP turn
  errored, was cancelled, ran out of quota, or ended with stop reason
  `refusal`, `max_tokens` or `max_turn_requests`;
- the agent produced no output (an empty reply or `(no output)`);
- the agent reported failure itself. Every agent step's system prompt ends
  with a short *Step result* protocol: the agent finishes its reply with
  `STEP_STATUS: ok` or `STEP_STATUS: failed: <reason>`, or, with
  `output_mapping`, puts `step_status: ok|failed` and `step_error` in its
  JSON. The line is stripped from the stored result;
- a field `output_mapping` asks for is missing from the output (all of them
  are required, as the output protocol tells the agent;
  `success_criteria.required` replaces that list when given);
- `success_criteria` given as a mapping does not hold:

```yaml
  success_criteria:
    required: [pr_url, summary]      # present and non-empty
    equals: {state: open}            # strings compare case-insensitively
    matches: {pr_url: "/pull/\\d+$"}  # regex searched in the value's text
    llm: "a PR that fixes the bug"   # optional, given to the meta-LLM only
```

Keys name fields of the agent's output, the same names `output_mapping` maps
from; `result` is the reply text of an agent without structured output. A
plain string `success_criteria` (and `fail_criteria`) is, as before, text for
the meta-LLM only. Unknown keys or a bad regex fail the workflow at load.

A failed step shows `status: failed` with `error` and `status_reason` in
`GET /api/v1/workflows/runs/{id}`; what of the agent's output still maps to
state is kept and shown next to it.

**Failures.** By default a failed agent step fails the run: every later step is
skipped, and a run whose *last* step failed ends `failed` too (it used to read
`completed`).

With `ignore_errors: true` the failure — any of the above, the concurrency
queue could not be joined, the meta-LLM rejected it — lands as
`{"error": "...", "ok": false}` under `output_key` (the step id when unset) and
the next step runs, so a later step can route on it or report it. The step is
still marked `failed`, and the run ends `completed` with
`outcome: completed_with_errors` (see [Run status](#run-status-and-outcome)). Cancelling or terminating the run still stops it.
There is no per-step wall-clock limit for agent steps; bound long work inside
the agent's own task.

**After the agent completes** (and passed the checks above), a meta-LLM call
analyzes the output when the workflow has `use_meta_llm: true` and a provider
is configured — without one it passes everything, so the outcome rests on the
deterministic checks alone. It decides:
- **PROCEED** — result is good, workflow continues
- **ASK_CLARIFICATION** — agent was blocked; UI shows a question form before proceeding
- **ASK_APPROVAL** — output needs human sign-off (falls through to the next `human_approval` step)

Configure the meta-LLM via `META_LLM_PROVIDER` / `META_LLM_MODEL` (default: haiku).

### `parallel` — fan-out to concurrent branches

Starts multiple branches in parallel. Each target step runs concurrently; edges define which steps are in the parallel group.

```yaml
- id: fan_out
  type: parallel
  max_parallel: 3      # max concurrent branches (default: unlimited)
  targets:
    - branch_a
    - branch_b
    - branch_c
```

### `join` — wait for all parallel branches

Waits for all incoming branches to complete before continuing.

```yaml
- id: fan_in
  type: join
  max_timeout: 300     # fail if branches don't finish within N seconds (default: unlimited)
```

### `switch` — conditional routing

Routes to one of several targets based on a condition expression. Conditions are evaluated in order; the first truthy condition wins. `when: null` is an unconditional default.

```yaml
- id: router
  type: switch
  routes:
    - when: "score > 4 and status != 'skip'"   # Python expression; state vars in scope
      next: high_priority
    - when: approved                            # simple bool state key
      next: standard_path
    - when: null                               # default fallback
      next: low_priority
```

**Expression syntax**: any Python expression using state variables. `&&` / `||` / `===` / `!==` are accepted as JS aliases and rewritten to Python equivalents. Available builtins: `len`, `str`, `int`, `float`, `bool`, `abs`, `min`, `max`, `sum`, `round`, `any`, `all`, `sorted`, `isinstance`.

### `python` — Python script

Either inline `code` or a script from the library (`script_id`). When both are
present the library copy wins, so a step always runs what the library holds.

```yaml
- id: transform
  type: python
  code: |
    output = state["items"][0]["value"]
  output_key: result

- id: normalize
  type: python
  script_id: normalize-payload    # from the script library
  sandbox: true                   # default — isolated execution
  sandbox_runtime: local          # local | docker | k8s
  sandbox_image: python:3.12-slim # docker / k8s only
  timeout_seconds: 60
  output_key: normalized
```

**Sandbox.** Enabled by default: the script runs in an isolated interpreter with
no access to the backend's env vars, tools, bash, installed libraries or system
dependencies. `state` arrives as JSON and the value assigned to `output` is
returned the same way, so both must be JSON-serialisable.

| runtime  | isolation |
|----------|-----------|
| `local`  | child `python -I -S` process under a **seccomp-bpf allow-list**: the kernel refuses `openat`, `socket`, `execve`, `clone` and everything outside a compute-only syscall set. Plus empty environment, no site-packages, throw-away cwd, CPU/memory rlimits, wall-clock timeout. |
| `docker` | throw-away container: networking disabled, read-only rootfs, no inherited env, memory limit, all capabilities dropped. |
| `k8s`    | one-shot `Never`-restart pod: service-account token unmounted, read-only rootfs, resource limits, deleted after the run. |

**Why the allow-list, and why `openat` is on the wrong side of it.** The
in-interpreter controls (cleared `sys.meta_path`, a blocked-module list, a
guarded `__import__`) live in the same interpreter as the code they filter, and
reflection reaches around them — `().__class__.__mro__[1].__subclasses__()` is
enough. The kernel filter is the actual boundary, and it goes up after every
permitted stdlib module is resident, so nothing can be loaded from disk
afterwards. A syscall filter cannot inspect a path, so the only way to stop a
script reading the pod's service-account token is to refuse it every file: a
script that reflects its way to `open` gets `PermissionError` from the kernel.

The filter is mandatory. If it cannot be installed — a non-x86_64 host, a kernel
without `CONFIG_SECCOMP_FILTER` — the sandbox refuses to run the script rather
than running it unprotected.

Because of this, a sandboxed `python` step needs only WRITE, on any runtime
including `local`. Only `sandbox: false` still requires ADMIN.

Set `sandbox: false` to keep the legacy behaviour — `exec` inside the backend
process, with full access to its environment and libraries. Use it only for
trusted infrastructure code.

**`local` is not a security boundary.** It clears the environment and filters
imports, which stops an honest script from reaching the backend by accident, but
the child process shares the pod: a script can read the mounted service-account
token with a plain `open()`. Only `docker` and `k8s` put a kernel boundary in the
way. So when `AUTH_ENFORCE_PERMISSIONS` is on, a python step needs ADMIN unless
it names `sandbox_runtime: docker` or `k8s` — `sandbox: false`, `local` and an
unset runtime are all the same privilege, and gating only the first would leave
ADMIN a formality that any WRITE holder walks around by leaving a field unset.

Sandbox defaults come from `SCRIPT_SANDBOX_IMAGE`, `SCRIPT_SANDBOX_TIMEOUT` and
`SCRIPT_SANDBOX_MEMORY_MB`; a step can override the first two.

### `combined_datasource` — fetch and filter in one step

Ordered `parts`, each a `data_source` part, a `python` part, or a nested
`combined_datasource`. Parts run in the order listed; any mix is allowed.

```yaml
- id: invoice_candidates
  type: combined_datasource
  output_key: invoice_candidates
  output: get_classification        # optional; default = last part
  parts:
    - {id: fetch_at, type: data_source, source: crm-projects,
       operation: list_projects_operations, params: {status: [10], page_size: 50}}
    - {id: sel_at, type: python, script_id: invoice-candidates-select, stream: fetch_at}
    - {id: cand, type: python,
       code: "output = {'project_ids': sorted(set(parts['sel_at']['ids']))}"}
    - {id: get_classification, type: data_source, source: crm-order-details,
       operation: get_order_details, params: {id: "{cand[project_ids]}"}}
```

- A part sees workflow state plus every earlier part's output by id:
  `{cand[project_ids]}` in params, `parts["sel_at"]` in python (a data source
  output named that way is loaded as a list; `stream: <part id>` gives
  `records()` instead).
- A data source param that resolves to a list (or a whole `{part}` naming a
  list stream) where the operation does not declare that param `array` is a
  loop: one call per element (`concurrency`, default the executor fan-out),
  results collected into one stream of `{"<param>": element, "result": ...}`.
  Per-element errors are collected in the trace; `fail_on_error: true` makes
  them fatal, `include_errors: true` keeps `{param, error}` records.
- Every part's output is written to `runs/<run_id>/<step>.<part>.md`; only the
  chosen output becomes the step output. The run API's step entry carries
  `parts` (status, `duration_ms`, `records`, `calls`, `error_count`, `errors`).
- Validated on save (REST and management MCP): unknown / forward / self part
  references, missing `source` / `operation` / script, unknown data sources,
  operations or scripts, destructive operations (use a `data_source` step).

### Script library

Reusable scripts live in MongoDB (`script_definitions`) and are referenced by
`script_id`. Each has a name, a description and the code. Saving from a Python
node is a save-by-name: an existing name answers `409` so the UI can ask before
overwriting.

**Inline bodies are captured on save.** A `python` step saved with inline `code`
and no `script_id` gets a library entry, and the step is rewritten to point at
it — whether the save came from the UI, the REST API, the chat assistant or the
management MCP server. Code an agent writes is therefore findable and editable
in one place instead of buried in one workflow's definition. The library id is
`<workflow_id>-<step_id>`, so re-saving updates that one entry and two workflows
with a `transform` step never fight over the same document. The inline `code`
stays on the step as the body the node shows when the library is unreachable;
`script_id` is what runs.

### `gbrain_*` — gbrain maintenance (integration steps)

`gbrain_events` (trigger), `gbrain_maintenance`, `gbrain_call` and
`gbrain_next_item` drive a gbrain brain running with carrier as its executor.
They are offered only while the workflow's team has an active gbrain brain and
only to integration admins; see [gbrain executor mode](gbrain.md#executor-mode-carrier-runs-gbrains-maintenance).
`GET /api/v1/step-types` lists the step types the caller may use. An agent
step may set `brain_write_prefixes` (a list, or one placeholder such as
`"{item.slug_prefixes}"`) to narrow its brain grant to those prefixes.

### `cron` — scheduled trigger

Entry-point step. Each firing creates a new run.

```yaml
- id: trigger
  type: cron
  schedule: "0 9 * * 1-5"             # 5-field cron
  timezone: Europe/Berlin             # optional, default UTC
  request_template: "Daily run on {date}"
  misfire: skip                       # optional: skip (default) | catch_up_once
  misfire_grace_s: 300                # optional, default CRON_MISFIRE_GRACE_S
  max_pending: 1                      # optional: 0 = no limit
```

The schedule is stored in MongoDB (`schedules`) and shared by every carrier
replica: each fire starts exactly one run, whichever replicas are up. Saving
the workflow reschedules it, disabling it stops the fires, and switching it
back on starts from the next fire time (no catch-up of the time it was off).

- **Missed fires.** Fires missed while carrier was down collapse into the
  latest one. If even that one is more than `misfire_grace_s` late, `skip`
  drops it and `catch_up_once` runs it once.
- **`max_pending`.** A fire is skipped while this many runs started by this
  step are still running or waiting (default 1: one at a time).
- Each run carries `trigger_message_id` `cron:<workflow>:<step>:<fire time>`
  and `trigger_info.scheduled_at`; a fire re-run after a replica died mid-fire
  starts no second run.

### `http` — webhook trigger

Entry-point step. Listens at `POST /api/v1/webhooks/{workflow-id}`. The request body is stored under `output_key`.

```yaml
- id: trigger
  type: http
  output_key: webhook_data
```

Incoming requests must include an `X-Webhook-Signature` header (HMAC-SHA256 of the body, keyed with `WEBHOOK_SECRET`).

### `pubsub` — Google Cloud Pub/Sub trigger

Entry-point step. The backend subscribes to the topic on startup (and whenever the workflow is saved); each message that matches `schema` creates a new run, with the decoded message body stored under `output_key` and delivery metadata — topic, subscription, message id, publish time, attributes — under `trigger_info`.

```yaml
- id: trigger
  type: pubsub
  topic: orders                       # short name, or projects/<p>/topics/orders
  output_key: event                   # downstream steps template {event.order_id}
  schema:                             # optional; non-matching events never start a run
    type: object
    required: [order_id]
    properties:
      order_id: { type: string }
```

Instead of repeating topic and schema, a step can point at a pre-configured [event](events.md); step fields override whatever the event sets:

```yaml
- id: trigger
  type: pubsub
  event: orders-events                # supplies topic, schema and subscription
  output_key: event
```

`datasource:` is the pre-events spelling of `event:` and still resolves, so workflows written before events existed keep working.

`subscription` may name an existing subscription to pull from. When it is left out, the backend creates one (`{PUBSUB_SUBSCRIPTION_PREFIX}{workflow-id}-{step-id}`) on first use and saves it back into the events — as an update to the event the step named, or as a new `pubsub-<topic>` event — so the next workflow can reuse it instead of creating another.

**Several workflows on one topic.** Every workflow that triggers on a topic gets every event, whichever way it is configured:

- Steps without a `subscription` each get their own, which is Pub/Sub's own fan-out.
- Steps that name the *same* subscription (typically by sharing an event) are served by a single streaming pull with several consumers behind it, and one arriving message starts a run for each of them. Opening one pull per step would make them compete, and Pub/Sub would hand each event to only one workflow. Each consumer's own `schema` still applies: a workflow whose schema does not match the event simply does not run.
- Backend replicas do compete on purpose: several replicas pull the same subscription, so an event starts one run cluster-wide rather than one per pod.

**When a trigger goes away.** Saving a workflow syncs its registrations, so deleting a `pubsub` node (or the whole workflow) stops the pull for it. Once a subscription has no trigger step left anywhere, the backend also deletes it — but only if it created it: a subscription named by a step or event is never removed. Set `PUBSUB_DELETE_ORPHANED_SUBSCRIPTIONS=false` to keep them. Shutdown never deletes anything: events published while the backend is down are waiting on restart.

Requires `PUBSUB_ENABLED=true` and `PUBSUB_PROJECT_ID` (see the configuration table); the service account needs `roles/pubsub.subscriber`, plus `roles/pubsub.editor` if the backend is to create subscriptions itself. Messages that fail schema validation are acknowledged and dropped so they cannot be redelivered forever — set `PUBSUB_DROP_INVALID_MESSAGES=false` to nack them instead and let topic-level retry or dead-lettering handle them.
