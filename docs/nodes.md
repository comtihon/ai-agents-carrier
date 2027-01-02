# Node reference

Every step type the engine supports, grouped by what it is for. For how steps
connect, how templates work and how failures propagate, read
[Workflows](workflows.md) first.

The fields every step shares (`id`, `type`, `name`, `description`, `when`,
`next`, `routes`, `output_key`, `max_loops`) are described in
[Common step fields](workflows.md#common-step-fields) and are not repeated in
the tables below. "Templated" means `{key}` placeholders are filled from state.

| Group | Types |
|---|---|
| [Triggers](#triggers) | `cron`, `http`, `pubsub`, `sentry_trigger` |
| [AI and agents](#ai-and-agents) | `llm`, `langgraph-agent`, `claude-agent`, `dynamic`, `execute` |
| [Tools and integrations](#tools-and-integrations) | `mcp`, `http_call`, `slack`, `git`, `github`, `sentry`, `pubsub_publish`, `gbrain_*` |
| [Data](#data) | `data_source`, `combined_datasource`, `python`, `data`, `storage` |
| [Control flow](#control-flow) | `switch`, `parallel`, `join`, `proceed_or`, `workflow` |
| [Human in the loop](#human-in-the-loop) | `human_approval`, `ask_context` |
| [Removed](#removed-types) | `llm_structured` |

The editor in carrier-bridge shows these as: Cron Trigger, HTTP Trigger,
Pub/Sub Trigger, Sentry Issue, LLM, Agent, Execute, MCP Tool, HTTP Call, Slack,
Sentry Action, Python, Data, Combined Datasource, Storage, Switch, Parallel,
Join (And), Proceed (Or), Sub-Workflow, Approval and Ask Context.

---

## Triggers

A trigger step is the first step of a workflow. When its event happens, carrier
starts a run and puts the event into state. When the run reaches the trigger
step, the step copies that into `output_key`. A run started by hand passes
through with an empty payload, so the workflow stays testable from the UI.

`http`, `pubsub` and `sentry_trigger` also set `request` to the JSON of the
payload when the run has no request of its own.

### `cron` — scheduled trigger {#cron}

Starts a run on a schedule.

```yaml
- id: trigger
  type: cron
  schedule: "0 9 * * 1-5"          # 09:00 on weekdays
  timezone: Europe/Berlin
  request_template: "Daily digest for {date}"
  misfire: skip                    # skip (default) | catch_up_once
  max_pending: 1
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `schedule` | one of | — | 5-field cron expression, read as standard cron does: weekdays are 0 or 7 (Sunday) to 6 (Saturday) or names (`mon-fri`), and when both the day of the month and the day of the week are restricted, a day that matches either fires. |
| `every` | one of | — | An interval instead: `15s`, `5m`, `2h`. A step with neither starts nothing. |
| `timezone` | no | `UTC` | IANA zone the expression is read in. An unknown zone falls back to UTC with a warning. |
| `request_template` | no | `Scheduled run of <workflow id>` | The run's `request`. Only `{now}` (ISO timestamp) and `{date}` (`YYYY-MM-DD`) are replaced. |
| `misfire` | no | `skip` | A fire more than `misfire_grace_s` late: `skip` drops it, `catch_up_once` runs it once. |
| `misfire_grace_s` | no | `CRON_MISFIRE_GRACE_S` | How late a fire may start and still count as on time. |
| `max_pending` | no | `1` | Skip a fire while this many runs started by this step are still running or waiting; `0` = no limit. |
| `output_key` | no | `trigger_info` | Where the trigger metadata goes. |

**Writes:** `{triggered_at, type: "cron"}` under `output_key`.

The next time of each schedule is stored in MongoDB and shared by every carrier
replica: each fire starts exactly one run, whichever replicas are up. Saving
the workflow reschedules it, disabling it stops the fires, and switching it
back on starts from the next fire time (no catch-up of the time it was off).
Fires missed while carrier was down collapse into the latest one. Each run
carries `trigger_message_id` `cron:<workflow>:<step>:<fire time>` and
`trigger_info.scheduled_at`; a fire re-run after a replica died mid-fire starts
no second run.

**Gotchas:** name the time zone for any "09:00 local" schedule; a fixed UTC hour
is an hour off for half the year where DST applies.

### `http` — webhook trigger {#http}

Starts a run when something posts to `POST /api/v1/webhooks/{workflow_id}`.

```yaml
- id: trigger
  type: http
  auth_mode: hmac                     # hmac | bearer | any
  signature_header: X-Hub-Signature-256
  output_key: webhook
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `auth_mode` | no | `hmac` | `hmac`: HMAC-SHA256 of the raw body. `bearer`: `Authorization: Bearer <token>`. `any`: either. |
| `webhook_secret` | for `hmac` | `WEBHOOK_SECRET` | HMAC key for this workflow. |
| `signature_header` | no | `X-Webhook-Signature` | Header that carries the signature, as bare hex or `sha256=<hex>`. |
| `bearer_token` | for `bearer` | — | Token the caller must send. |
| `output_key` | no | `trigger_payload` | Where the request body goes. |

**Writes:** the parsed JSON body under `output_key`. A body that is not JSON
arrives as `{"raw": "<text>"}`. A top-level `request` field in the body becomes
the run's `request`; otherwise the whole body, as JSON, does.

**Gotchas:** the endpoint answers `503` when the configured mode has no secret
or token, and `403` on a bad signature. It checks that the workflow is enabled
only after authentication. `webhook_secret` and `bearer_token` are stored in
the workflow definition in plain text; prefer the global `WEBHOOK_SECRET` when
one secret is enough. Only the first `http` step of a workflow is read.

### `pubsub` — Google Cloud Pub/Sub trigger {#pubsub}

Starts a run for each message on a Pub/Sub topic.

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

| Field | Required | Default | Meaning |
|---|---|---|---|
| `topic` | yes, unless `event` gives it | — | Topic short name (resolved against `project_id` or `PUBSUB_PROJECT_ID`) or full path. |
| `event` | no | — | Id of a pre-configured [event](events.md) that supplies topic, schema and subscription. Step fields override it. `datasource` is the older spelling and still works. |
| `subscription` | no | created on first use | An existing subscription to pull from. |
| `schema` | no | — | JSON Schema. Messages that do not match start no run. |
| `project_id` | no | `PUBSUB_PROJECT_ID` | Project for a short topic name. |
| `ack_deadline_seconds` | no | `PUBSUB_ACK_DEADLINE_SECONDS` | Ack deadline of a subscription carrier creates. |
| `max_messages` | no | `PUBSUB_MAX_MESSAGES` | Flow control for the pull. |
| `request_template` | no | the message body as JSON | The run's `request`. Only `{now}` and `{date}` are replaced. |
| `output_key` | no | `trigger_payload` | Where the decoded message body goes. |

**Writes:** the decoded body under `output_key`, and `trigger_info` with topic,
subscription, message id, publish time, attributes, `triggered_at` and
`step_id`.

**Subscriptions.** When `subscription` is left out, the backend creates one
(`{PUBSUB_SUBSCRIPTION_PREFIX}{workflow-id}-{step-id}`) on first use and saves it
back into the events — as an update to the event the step named, or as a new
`pubsub-<topic>` event — so the next workflow can reuse it.

**Several workflows on one topic.** Every workflow that triggers on a topic gets
every event:

- Steps without a `subscription` each get their own, which is Pub/Sub's own fan-out.
- Steps that name the same subscription (typically by sharing an event) share
  one streaming pull, and one message starts a run for each of them. Each
  step's own `schema` still applies.
- Backend replicas compete on purpose: an event starts one run cluster-wide,
  not one per pod.

**When a trigger goes away.** Saving a workflow syncs its registrations, so
deleting a `pubsub` node (or the whole workflow) stops the pull. Once a
subscription has no trigger step left anywhere, the backend deletes it — but
only if it created it. Set `PUBSUB_DELETE_ORPHANED_SUBSCRIPTIONS=false` to keep
them. Shutdown never deletes anything.

**Gotchas:** requires `PUBSUB_ENABLED=true` and `PUBSUB_PROJECT_ID`; the service
account needs `roles/pubsub.subscriber`, plus `roles/pubsub.editor` if carrier
creates subscriptions. Messages that fail schema validation are acked and
dropped; set `PUBSUB_DROP_INVALID_MESSAGES=false` to nack them instead. The
message is acked once the run is saved, not when it finishes; a redelivered
message that already started a run of this workflow starts no second one.

### `sentry_trigger` — Sentry issue trigger {#sentry_trigger}

Starts a run when Sentry reports a matching issue. Fields, deduplication and
the shape of `{sentry_issue}` are documented in
[Sentry: `sentry_trigger`](sentry.md#sentry_trigger-sentry-issue-trigger).

```yaml
- id: trigger
  type: sentry_trigger
  actions: [created]
  projects: [backend]
  levels: [error, fatal]
```

**Writes:** the normalized issue under `output_key` (default `sentry_issue`),
and the delivery metadata under `trigger_info`.

---

## AI and agents

### `llm` — one LLM call {#llm}

One prompt, one answer, no tools. Use it to plan, classify, summarise or write
text between other steps.

```yaml
- id: plan
  type: llm
  system_prompt: "You are a planning assistant. Answer with a numbered plan."
  user_template: "Ticket {ticket.key}: {ticket.summary}\n\n{ticket.description}"
  model: claude-sonnet-4-5          # optional override
  output_key: plan
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `system_prompt` | no | `""` | System message. Not templated. |
| `user_template` | no | `{request}` | User message. Templated. |
| `llm_provider` | no | backend default | Provider override (a configured LLM integration). |
| `model` | no | backend default | Model override. |
| `stream` | no | — | State key holding a `data_source` result to read. |
| `stream_mode` | no | `sample` | `sample`: add the record count and the first few records to the prompt. `map_reduce`: run the prompt per chunk of records, then once over the answers. |
| `sample_records` | no | `5` | Records shown in `sample` mode. |
| `chunk_items`, `chunk_bytes`, `max_chunks` | no | `STREAM_CHUNK_ITEMS`, `STREAM_CHUNK_BYTES`, `STREAM_MAX_CHUNKS` | Chunking in `map_reduce` mode. |
| `chunk_template` | no | built-in | Per-chunk prompt; gets `{chunk}`, `{chunk_index}`, `{total_items}` and state. |
| `reduce_template` | no | built-in | Combining prompt; gets `{parts}`, `{total_items}` and state. |
| `ignore_errors` | no | `false` | `true`: the run goes on after an error. |
| `output_key` | no | step id | Where the answer goes. |

**Writes:** the model's text under `output_key`.

**Failure:** an error is stored as `{"error": "..."}` under `output_key` and
fails the run. With `ignore_errors: true` the run goes on, and later steps can
read it; see [Failure handling](workflows.md#failure-handling).

**Gotchas:** the answer is a string, even if you ask for JSON. Parse it in a
`python` step, or use an agent step with `output_mapping` when you need fields.
`map_reduce` costs one call per chunk plus one, and the combining pass sees the
answers, not the records. Reducing the data in a `python` step first is cheaper
and exact.

### `langgraph-agent` / `claude-agent` — agent step {#agent}

Runs a registered agent on a task and waits for its result. The agent can use
tools (MCP servers, data sources, GitHub, gbrain) and can run for a long time;
the run is suspended (`waiting_agent`) and checkpointed while it works. The two
type names behave the same. Agents, runtimes, runners and pools are described
in [Agents and runners](agents.md); add-ons in [Add-ons](add-ons.md).

```yaml
- id: fix
  type: claude-agent
  agent_id: bugfixer                 # must exist in /api/v1/agents
  input_mapping:                     # state key -> key the agent sees
    request: task
    sentry_issue: issue
  output_mapping:                    # key the agent returns -> state key
    pr_url: pr_url
    summary: fix_summary
  success_criteria: "A pull request URL is returned and the fix has a test."
  github_repositories: [acme/backend]
  runtime: {kind: docker}
  routes:
    - {when: pr_url, next: link}
    - {next: notify_failure}
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `agent_id` | yes | — | The agent definition to run. Agents granted to the workflow count. |
| `input_mapping` | no | whole state | `{state_key: agent_key}`. Only the listed keys are sent, renamed. |
| `output_mapping` | no | — | `{agent_key: state_key}`. Lifts fields from the agent's result into state. Also tells the agent which fields it must return. |
| `output_key` | no | — | Where the agent's `result` goes when there is no `output_mapping`. |
| `runtime` | no | agent's default | Where this use of the agent runs: `{kind: default \| local \| docker \| k8s}`, `{kind: runner, runner_id, acp_agent}` or `{kind: pool, pool_id}`. |
| `runtime_override` | no | — | Older form of `runtime`: `local`, `docker` or `k8s`. |
| `addons` | no | agent's own | Add-ons for this use. Replace the agent's add-ons of the same type; data source add-ons merge by `source_id`. |
| `env_vars` | no | — | Extra env vars: `[{name, value}]` or `[{name, from_config}]`. `from_config` only reads keys listed in `AGENT_FORWARDED_CONFIG_KEYS`. |
| `github_repositories` | no | all the app can reach | Narrow the GitHub App token the agent gets to these repos. |
| `github_read_only` | no | `false` | The agent can only read on git hosts. See [below](#dynamic-github-read-only). |
| `github_fallback_app` | no | — | GitHub App that commits the agent's [merges with workflow files](github.md#merges-with-workflow-files) in these repos. No template. |
| `mcp_access` | no | — | `{server: level \| null}`: narrow the agent's MCP servers for this step (`tools`, `permissions`, `git_read`; `null` denies the server). Can only restrict. See [Add-ons → Access levels](add-ons.md#access-levels). |
| `compression_level` | no | agent's, else `none` | `none`, `lite`, `full` or `ultra`: tell the agent to answer tersely. |
| `user_template` | no | — | The agent's whole task, templated from state. The run's `request` and the rest of state stay out of the prompt unless `input_mapping` names them. |
| `images` | no | — | ACP agents only: one placeholder, such as `"{input.images}"`, that names the pictures shown to the agent with its task. A [connected app](connected-apps.md) sends pictures with a run; the state only holds references to them. The step fails if the agent cannot look at pictures. |
| `model`, `reasoning_effort`, `acp_config_options` | no | agent's | ACP agents only: session options for this step (see below). Templated; a value that renders empty is dropped. |
| `success_criteria` | no | — | A mapping checked without an LLM (`required`, `equals`, `matches`, optional `llm` text for the meta-LLM), or plain text for the meta-LLM only. See *Step outcome*. |
| `fail_criteria` | no | — | Text for the meta-LLM quality gate. |
| `brain_write_prefixes` | no | — | A list, or one placeholder such as `"{item.slug_prefixes}"`: narrows this visit's gbrain grant to those prefixes. |
| `ignore_errors` | no | `false` | On failure store `{error, ok: false}` under `output_key` (or the step id) and continue. |
| `on_start_publish` | no | — | A Pub/Sub message (same fields as [`pubsub_publish`](#pubsub_publish)) sent when the agent actually starts, after any concurrency queue. A failed publish is logged, not fatal. |
| `image` / `image_override` | no | agent's image | Container image, `docker` runtime only. |
| `health_timeout` | no | agent's | Seconds to wait for a spawned agent to become healthy (`local`, `docker`). |
| `pvc_mount_point`, `pvc_name`, `pvc_ttl` | no | —, `pvc-<run id>`, `1h` | Mount a run-scoped volume (k8s). |
| `slack_notifications`, `slack_channel`, `slack_payload` | no | — | Slack add-on on the step: post the agent's questions to Slack and read answers from the thread. |
| `routes` | no | — | Up to any number of routes, evaluated after `output_mapping` is merged. |

**What the agent receives.** One user message built from the mapped input: the
value of `request`, `task` or `prompt` first, then every other key as a
`## key` section, unless `user_template` is set: then the rendered template is
the whole task. The agent's own system prompt comes from its definition;
`system_prompt` is not read on agent steps.

**Model and reasoning effort per step (ACP agents).** An ACP agent's session
options can be chosen per step without touching the agent's default:

```yaml
- id: model
  type: claude-agent
  agent_id: box-codex              # an ACP agent (codex-acp on a runner)
  model: gpt-6-sol                 # session/set_config_option model
  reasoning_effort: "{mode[effort]}"   # rendered from state
  acp_config_options:              # any other configId the adapter offers
    fast-mode: "off"
```

They are laid over the agent's `agent_input.acp_config_options` (the step wins
per configId) and set with `session/set_config_option` before the first prompt,
and again when a parked session is reloaded. The ids are the adapter's: codex-acp
offers `model`, `reasoning_effort`, `mode`, `collaboration_mode` and
`fast-mode`, and lists the accepted values in the `configOptions` of its
`session/new` reply. An adapter that refuses an option, or setting these on an
agent that is not ACP, fails the step before any prompt.

**Writes:**

- With `output_mapping`: each mapped field under its state key. If the agent
  returned none of the fields, the step fails ("returned unstructured output").
- Else with `output_key`: the agent's `result` under `output_key`.
- Else: every key the agent returned, merged into state.

Plus bookkeeping the UI reads: token usage, progress, the meta-LLM verdict
(`_meta_llm_result`) and the workspace report.

**Step outcome.** Carrier decides whether the step succeeded without an LLM
first. The step **fails** when:

- the agent could not be spawned, its runner stayed offline, the ACP turn
  errored, was cancelled, ran out of quota, or ended with stop reason
  `refusal`, `max_tokens` or `max_turn_requests`;
- the agent produced no output (an empty reply or `(no output)`);
- the agent reported failure itself: every agent step's system prompt ends with
  a *Step result* protocol, and the agent finishes with `STEP_STATUS: ok` or
  `STEP_STATUS: failed: <reason>` (with `output_mapping`: `step_status` and
  `step_error` in its JSON). The line is stripped from the stored result.
  When only a person can fix what stopped it (a permission or credential it
  lacks, such as a token without a scope the change needs, or a
  decision that is not the agent's), the agent reports
  `STEP_STATUS: needs_human: <what the person must do>` (`step_status:
  needs_human`; `blocked` counts the same). The step still fails; in a dynamic
  workflow it ends the run as `needs_human` (see [Workflows](workflows.md));
- a field `output_mapping` asks for is missing (all are required;
  `success_criteria.required` replaces that list when given);
- `success_criteria` given as a mapping does not hold:

```yaml
  success_criteria:
    required: [pr_url, summary]      # present and non-empty
    equals: {state: open}            # strings compare case-insensitively
    matches: {pr_url: "/pull/\\d+$"}  # regex searched in the value's text
    llm: "a PR that fixes the bug"   # optional, given to the meta-LLM only
```

Keys name fields of the agent's output; `result` is the reply text of an agent
without structured output. Unknown keys or a bad regex fail the workflow at
load.

**Quality gate.** Then, when the workflow has `use_meta_llm: true` and a
provider is configured (`META_LLM_PROVIDER` / `META_LLM_MODEL`), a small LLM
checks the result against the task and your criteria text. Without a provider
it passes everything, so the outcome rests on the checks above. A rejection
fails the step and shows the reason next to what the agent produced. If the
gate itself errors, the result passes.

**Questions.** An agent that cannot continue asks a question. The run pauses
(`waiting_approval`, step `waiting_clarification`); the answer is sent to the
agent, which runs again with it.

**Failure:** any of the above fails the step and the run: later steps are
skipped, and a run whose last step failed ends `failed`. `ignore_errors: true`
turns them into `{"error": "...", "ok": false}` under `output_key` (the step id
when unset) and the run goes on; the step is still marked `failed` and the run
succeeds with `outcome: completed_with_errors`, also if it was the last step (see
[Run status and outcome](workflows.md#run-status-and-outcome)). Cancelling the
run still stops it.

**Gotchas:** there is no wall-clock limit on an agent step. Agent steps are not
counted by the loop guard. When `output_mapping` is set, `output_key` is not
written; use one or the other. A loop back to the same agent step passes the
previous attempt as `previous_task`.

### `dynamic` — a team of agents planned by a meta-agent {#dynamic}

Runs a DAG of jobs, each one agent doing one part of the work. A meta-agent
plans the jobs from the request, picks an agent from the pool for each, and
reacts when a job asks a question, fails, or a validator asks for changes. Use
it when the work does not have a fixed shape.

```yaml
- id: build
  type: dynamic
  request_template: "Implement {ticket.key}: {ticket.summary}"
  automation: plan                     # ask | plan | auto | bypass
  agent_pool:
    - {agent_id: planner, categories: [planning]}
    - {agent_id: engineer, max_instances: 3, categories: [execution, integration]}
    - {agent_id: reviewer, categories: [validation]}
  jobs:
    validation: {min: 1, max: 2}
  repo:
    url: https://github.com/acme/backend
    base_branch: main
    verify: ["make test"]
  limits: {max_total_jobs: 20, max_parallel: 3}
  output_key: build_result
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `agent_pool` | yes | — | Agents the meta-agent may use: `agent_id`, `max_instances` (1–32, default 1), `categories` (empty = any), per-workflow `runtime` / `addons` as on agent steps, and `mcp_access` (narrows that agent's MCP servers in its jobs, on top of the step's). `role`, `optional` and `when`: see [roles](#dynamic-roles). |
| `independent_of` | no | `[]` | Dynamic steps whose workers must not work in this one. See [roles](#dynamic-roles). |
| `default_agent` | no | `true` | Offer the built-in `carrier-default` agent as the lowest-priority fallback for jobs no pool agent fits; with it on, `agent_pool` may be empty. See [the built-in default agent](agents.md#the-built-in-default-agent). |
| `jobs` | no | planning 0–5, execution 0–8, validation 0–4, integration 0–1 | `{category: {min, max}}` job slots per category. |
| `plan` | no | — | An authored job list (`id`, `category`, `agent_id`, `title`, `prompt`, `depends_on`, `owns`, `datasources`, [`helper`](#dynamic-helper), [`optional`, `when`](#dynamic-optional-jobs), [`context`](#dynamic-job-context)). When set, the meta-agent does not plan; it only reacts to events. |
| `automation` | no | `plan` | Which meta-agent decisions wait for a person. `ask`: plans, rearrangements, questions, escalations. `plan`: the plan, questions and escalations. `auto`: questions and escalations. `bypass`: nothing. |
| `ask_when_stuck` | no | `false` | When only a person can remove what stops the agents, wait for them instead of ending with `needs_human`. See [asking when stuck](#dynamic-stuck). |
| `login_required` | no | `false` | Only somebody Carrier knows may approve plans, changes of them and budgets, as with [`human_approval`](#human_approval). Questions of the meta-agent can still be answered without. |
| `datasources` | no | `[]` | Data sources the meta-agent may hand to jobs: `{source_id, operations, description}`. |
| `limits` | no | see right | `max_total_jobs` (30), `max_retries` (2), `max_rearrangements` (10), `max_replans` (2), `max_parallel` (4), `max_review_rounds` (3), `token_budget` (none), `ask_for_tokens` (false). See [token budget](#dynamic-token-budget). |
| `repo` | no | — | `{url, base_branch, verify}`: git conventions for coding jobs; `verify` commands run on the integrated head. |
| `shared_volume` | no | — | `{mount_point, ttl}`: one volume every job mounts (k8s). |
| `github_repositories` | no | `[]` | `owner/name` repositories every job may work on, as on an agent step: they scope the jobs' GitHub App tokens and read-only git credentials (`git_read`). May be templates, such as `{github_event.repo}`; one that names no repository fails the step. |
| `github_read_only` | no | `false` | No job can write on a git host, whatever its place in the pool says. See [below](#dynamic-github-read-only). |
| `github_fallback_app` | no | — | GitHub App that commits the jobs' [merges with workflow files](github.md#merges-with-workflow-files), as on an agent step. |
| `mcp_access` | no | `{}` | `{server: level \| null}` for every job, as on an agent step; a pool entry's `mcp_access` narrows further. See [Add-ons → Access levels](add-ons.md#access-levels). |
| `dispatcher_provider`, `dispatcher_model`, `dispatcher_instructions` | no | `META_LLM_*` | Meta-agent model and extra instructions. |
| `request_template` | no | `{request}` | The request the meta-agent plans from. Templated. |
| `output_key` | no | step id | Where the result goes. |

**Writes** under `output_key`; `output_mapping` (`{result key: state key}`)
copies single fields. Decisions a person made are appended to
`approval_history`.

| Key | Meaning |
|---|---|
| `status`, `summary`, `error` | How the step ended: `completed`, `needs_human` or `failed`. |
| `jobs` | Job id → its category, agent, status and output. The output is that of the last successful attempt, or of a validator that returned `verdict: fail`, also when it asked for a person and its attempt failed. |
| `approved` | `true` when the step completed and, if any job reported a `head_sha`, `validated_head_sha` is the one pushed last. A plan that pushes commits and has no validation job is never approved. |
| `validated_head_sha` | The commit the latest finished validation job passed: the last one the jobs it depends on had pushed when it started. `null` when it did not pass, or there was none. |
| `blocked_by_repository` | Why no commit of the jobs can help, else `null`. |
| `proposed_change` | Edits a job needs in files it may not push, else `null`. See [below](#proposed-change). |
| `needs_human`, `needs_human_question` | Only when a person must act. |
| `needs_human_solution` | `{do_first, solution, then}`, when an agent knows how to go on once a person has acted or agreed. |
| `explanation` | For the comment to a person, whenever the workflow cannot go on; never empty. The question, else why no commit can help, else the last results of the jobs: `feedback`, `outside_change`, `summary` or `result`, where these are sentences. Data, blocks of code and the text of an error are left out, because the comment may be public. |
| `budget_exceeded` | Whether the step ended because of `limits.token_budget`. |
| `tokens_used`, `token_budget`, `usage_unknown_jobs` | See [token budget](#dynamic-token-budget). |

**Commits and validation:** a `fail` verdict sends the work back to its coder.
A coder that then reports no new `head_sha` is escalated (in `bypass`: the step
ends with `needs_human`). When no commit can help, because the failing check
fails on the base branch, too, or for something outside the change, the coder
returns `outside_change: "<why>"` instead. That ends the step as `completed`
with `approved: false` and the reason in `blocked_by_repository`, so that the
workflow can report it once. Next to a new `head_sha` the field is ignored.

**Roles:**{#dynamic-roles} an entry of `agent_pool` can ask for a role, or for one of several in
order of preference. `agent_id` then names the place for the `plan` and is the agent
to use when nobody has the role:

```yaml
agent_pool:
  - {agent_id: carrier-validator, role: [reviewer, validator], categories: [validation]}
  - role: researcher
    optional: true
    categories: [planning]
    when: "look['result']['internal_sources'] == True"
```

[Who is taken](agents.md#roles) is decided once for each run of the step; nobody takes
two places. Without an agent for a role and without `agent_id` the step fails, unless
the entry is `optional`. It also fails when the agent `agent_id` names is gone or can be
changed by others than the workflow's owner, unless carrier or an integration shipped it: somebody
could have made another agent of that name.

`independent_of: [<step id>, …]` on the step keeps out every agent that did more than
validate in those dynamic steps of the run, so that nobody checks their own work. When
nobody else is left for a place, the step ends with `needs_human` and `approved: false`.

`github_repositories` of an entry replaces the step's for the jobs of that agent, so that
one of them can read other repositories than the rest. An entry that is exactly one
placeholder may name a list: `["{opened.result.research_repositories}"]`. The step's
`github_fallback_app` does not apply to it. An empty list is refused, since it would mean
all repositories.

`when` is for optional roles: a [condition](workflows.md#routing-routes-and-switch) on the state. The place stays empty
unless it holds, also when it cannot be evaluated, and an agent that has the role then
takes no other place of the pool either.

**Jobs a plan can do without:**{#dynamic-optional-jobs} a job of the `plan` can be left out or
fail without ending the step, such as a quick look for bugs that a validator checks:

```yaml
plan:
  - {id: bugs, category: planning, agent_id: bug-spotter, title: Spot bugs, prompt: "…",
     optional: true, when: "look['result'].get('changes_code') != False"}
  - {id: qa, category: validation, agent_id: validator, title: Validate, prompt: "…",
     depends_on: [bugs]}
```

- `when` is a [condition](workflows.md#routing-routes-and-switch) on the state at the start
  of the step. If it does not hold, the job is left out, and the jobs that depend on it
  depend on what it depended on. A condition that cannot be evaluated keeps the job.
- `optional: true`: when the job fails for good or needs a person, it is `skipped` and the
  step goes on. The jobs that depend on it find it in `upstream` with `output: null` and
  the reason in `missing`. Waiting for quota is no failure.
- Neither is allowed on a validation job: a check that did not happen must not look like
  one that passed.

**What only one job gets:**{#dynamic-job-context} all jobs get the same request. `context` of a job in the
`plan` is a text for this job alone, in its prompt under `context`:

```yaml
plan:
  - id: bugs
    category: validation
    agent_id: bug-spotter
    prompt: Look for bugs in the change in `context`.
    context:
      - {when: "change['ok']", text: "{change.result.text}"}
      - {text: "carrier could not read the change. Read it yourself."}
```

It is one template, or a list of `{when, text}`, of which the first entry counts whose
[condition](workflows.md#routing-routes-and-switch) holds for the state at the start of the step. An entry without
`when` always fits, and one whose condition cannot be evaluated is passed over. When none fits, or the
text is empty, the job gets no `context`. `prompt` is no template. Text others wrote needs a fence it
cannot end, as the one of [`git`](#git) is.

**Asking another agent:**{#dynamic-helper} a job of the `plan` with `helper: <agent_id or role>` can
answer once with `delegate: "<what to look up>"`. The helper gets the request as a job
of its own, and the job that asked runs again with the result, without a decision of
the meta-agent. When the helper fails, or nobody has its role, the job is told so and
goes on.

**Files a job may not push:**{#proposed-change} a coder that needs a change in such a file pushes
the rest and returns the exact edits:

```json
{"summary": "…", "head_sha": "…",
 "proposed_change": {"reason": "why it is needed",
   "edits": [{"path": "ci/build.yml", "find": "version: 22", "replace": "version: 24", "all": false}]}}
```

`find` is text that is in the file exactly once, or anywhere with `all: true`.
The step then ends as `completed` with `approved: false` and the change in
`proposed_change`. No validation runs: the work is not complete before somebody
decided about the edits. It wins over `outside_change`. At most 50 edits, 8000
bytes per text; a change that cannot be read is logged and ignored.

What becomes of the change is up to the workflow. Route on it first:

```yaml
routes:
  - {when: "work.get('proposed_change')", next: check_workflow}
```

A workflow that does not know the field sees `needs_human: true` with the reason
and the paths in `needs_human_question`. The `github` step can check and commit
such changes in workflow files of GitHub Actions:
[Changes agents may not push](github.md#changes-agents-may-not-push).

**Pausing:** a decision that needs a person pauses the run at the step
(`waiting_approval`) with Approve / Reject; jobs already running keep running.
With the Slack add-on fields on the step (`slack_notifications`,
`slack_channel`, `slack_payload`), open decisions are also posted to Slack.
Rejecting a decision is an instruction to the meta-agent, not the end of the
run.

**Failure:** a failed DAG fails the step. A manual retry keeps finished jobs.
The next attempt of a failed job is told why the last one failed. So is a job added
later, about jobs of its category that were given up.
An answer of the meta-agent that cannot be used is sent back twice with what is
wrong; after that it is asked again later (30 seconds, 2 and 8 minutes, also
across restarts) while running jobs go on. Then the step fails.
A job attempt that hits its runtime's usage limit fails the step when the
workflow has `fail_on_quota: true` (the default). Otherwise it is not a
failure: the job waits for the quota and runs again, without using a retry or
asking the meta-agent ([usage limits](workflows.md#usage-limits-and-credits-fail_on_quota)).

**Gotchas:** each job attempt runs as a child run, through the same code as an
agent step, so runtimes, add-ons and the quality gate apply. The step is
validated on save: an empty pool, a job slot no pool agent may fill, or an
inconsistent `plan` is refused.

#### Asking when stuck {#dynamic-stuck}

An agent that needs a person may return `proposed_solution` next to it (it is asked for one with
`ask_when_stuck: true`, or when a step of the workflow names `needs_human_solution`):
`{"do_first": what they have to do themselves, "solution": what the agent would do
then, "then": how it is checked}`. With `ask_when_stuck: true` the step pauses, in
every `automation` mode, and shows the question and the solution in Approvals, and in
Slack with the add-on fields.

* **Approve:** the job starts again. Its notes have the solution and the person's
  `reason`, if they gave one. Without a solution the approval says that the problem
  is solved, and the agent looks again. When validators do not agree within
  `max_review_rounds`, it grants another set of rounds.
* **Reject:** the step ends as it does without the option, with `needs_human: true`.

Without the option the solution is in `needs_human_solution`, for a workflow that
asks with a [`human_approval`](#human_approval) of its own. A place nobody is left
for (see [roles](#dynamic-roles)) always ends the step.

#### Token budget {#dynamic-token-budget}

`limits.token_budget` is a whole number of at least 1; without it, or with
`null`, there is no limit. `0` is refused.

* Counted are input (cached input included) and output tokens of every agent
  job, attempt and resume, of the quality gate on their output, and of the
  meta-agent. They add up over **all runs for the same pull request**
  (`repo#pr_number` of the run's `trigger_payload`, whatever the workflow), or
  over the run when no pull request started it. Deleting a run does not give
  its tokens back.
* The budget is checked before every start and whenever usage arrives: when an
  attempt ends, and while it works if its agent reports live usage. An agent
  that reports only at the end can go over the budget by one attempt.
* When it is used up, no job starts, running ones are stopped, and the step
  ends with `needs_human: true`, `budget_exceeded: true` and one question that
  names the used and the allowed tokens, in every `automation` mode.
* With `limits.ask_for_tokens: true` (or `ask_when_stuck`) a person is asked
  first. The request names the number: half of the budget, and what was used
  beyond it. Approved, it counts for this pull request only, and the stopped jobs
  start again. Rejected, the step ends as above. Every further amount is asked for
  again. Whoever may decide approvals may allow it, also with a tool: they could change
  the limit in the workflow as well.
* `tokens_used` is `{input, cached_input, output, total}`: `cached_input` is
  part of `input`, `total` is `input + output`. `usage_unknown_jobs` lists the
  jobs with an attempt that did not say what it used, or was cut off; the real
  number is higher then. ACP adapters report usage with the end of a turn, if
  at all; HTTP agents with `token_usage` in their final output, or live with
  `__token__:` messages.

#### Only reading on git hosts {#dynamic-github-read-only}

An empty `github_repositories` limits nothing: the agents get what the GitHub App reaches. `github_read_only: true`, on a
`dynamic` or an agent step, takes every way to change something away that Carrier would give them, with or without
repositories:

- Tokens of the GitHub App for command-line tools, and the grant for its MCP server, have read permissions only.
  `github_fallback_app` is ignored. Without `github_repositories` there are no git credentials for cloning either, as ever.
- A credential for a git host that Carrier did not mint cannot be limited, so it is withheld: variables of `AGENT_TOOLS`,
  `AGENT_FORWARDED_CONFIG_KEYS` and `env_vars`, and MCP servers that do not sign in as the App or run as a process. They are
  recognized by name: `github`, `gitlab`, `bitbucket`, `gitea` or `forgejo` in it, or `git`, `gh`, `glab` or `pat` as a word.
  A tool or server recognized like this gets no credential but the App's.
- An agent made for git repositories does not start when its MCP server cannot be limited.

It holds for every attempt, for jobs added later and after a restart, and no plan of the meta-agent can change it.
**What it does not limit:** a credential whose name does not tell what it is for, data sources, other MCP servers, what is
in the image of the agent, and what a connected machine has itself, such as its own `git` login.

### `execute` — run a coding task in OpenHands {#execute}

Sends instructions to an OpenHands instance working on a repository. Needs
OpenHands configured on the backend.

```yaml
- id: implement
  type: execute
  when: approved
  repo_template: "{repo}"
  branch_template: "fix/{ticket.key}"
  instructions_template: "Implement {ticket.key} per the plan:\n{plan}"
  output_key: implementation
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `repo_template` | no | `{repo}` | Repository. Templated. |
| `instructions_template` | no | `{plan}` | Task. Templated. |
| `branch_template` | no | — | Branch. Templated. |
| `conversation_id` | no | — | Name to share one OpenHands conversation across several `execute` steps. |
| `stop_on_failure` | no | `false` | `true`: an error fails the run at once. |
| `output_key` | no | `<id>_result` | Where the result goes. |

**Writes:** the OpenHands result under `output_key`. The conversation id is kept
so a restarted run resumes the same conversation.

**Failure:** by default the error is stored under `output_key` and the step
marks itself failed, so the run stops there. Without OpenHands
configured, the step writes `"OpenHands not configured"` and the run goes on.

---

## Tools and integrations

### `mcp` — call one MCP tool {#mcp}

Calls a tool of a configured MCP integration directly, without an LLM.

```yaml
- id: fetch_issue
  type: mcp
  tool: jira_get_issue
  tool_input:
    issue_key: "{ticket_key}"
  output_key: issue_text
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `tool` | yes | — | Tool name, as exposed by the MCP integrations (see [MCP integrations](mcp-integrations.md)). |
| `tool_input` | no | `{}` | Arguments. Each value is rendered as a string template. |
| `output_key` | no | — | Where the tool's text output goes. |

**Writes:** the tool's output as text under `output_key`. Text attachments are
decoded; binary ones become a placeholder. The text is cut at 4,000 characters.

**Failure:** an unknown tool or a tool error is stored (under `output_key`, else
`error`) and the run stops there.

**Gotchas:** every argument is sent as a string; a placeholder for a missing key
sends an empty string (logged as a warning). For structured or long output, use
an agent step or a `data_source`.

### `http_call` — outbound HTTP request {#http_call}

```yaml
- id: create_ticket
  type: http_call
  url: "https://api.example.com/issues"
  method: POST
  headers:
    X-Request-Source: carrier
  body:
    title: "{summary}"
    labels: "{labels}"            # a whole-placeholder list is sent as a list
  output_key: ticket
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `url` | yes | — | Templated. |
| `method` | no | `GET` | `GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `HEAD`. |
| `headers` | no | `{}` | Values templated. |
| `body` | no | — | JSON body, templated deeply. Not sent for `GET`, `DELETE`, `HEAD`. |
| `auth` | no | — | `service_identity`: add the service's own OAuth2 bearer token. Only sent to hosts allowed for it. |
| `auth_identity` | no | default identity | Which configured service identity to use. |
| `ignore_http_errors` | no | `false` | `true`: a 4xx/5xx response is a result like any other; the step succeeds. |
| `ignore_errors` | no | `false` | `true`: the run goes on after any error. |
| `output_key` | no | step id | Where the response goes. |

**Writes:** `{status, body}` under `output_key`; `body` is the response text with
secrets redacted.

**Failure:** an HTTP status of 400 or more fails the run, unless
`ignore_http_errors` is set. So does a blocked target (metadata server, private
address not in `EGRESS_ALLOWED_INTERNAL_HOSTS`), and a request that gets no answer
(connection refused, timeout), whose error is stored as `{"error": "..."}`. Only
the latter is tried again with `retry`.

With `ignore_errors: true` the run goes on after each of these, a 4xx/5xx
included: the step is marked `failed` and stores `{"error": "..."}`. To read the
`status` and `body` of a 4xx/5xx, set `ignore_http_errors`. Both can be set: then
such a response is a result, and only the other errors are failures, which are
ignored.

**Gotchas:** the timeout is 60 seconds. Explicit `headers` win over the
injected service token. Do not put tokens in a workflow definition; use a
[data source](data-sources.md) for authenticated APIs.

### `slack` — post to or read from a chat provider {#slack}

One step type for every chat provider; `provider` names it (`slack` today).

```yaml
- id: read_commands
  type: slack
  action: history
  channel: "C0123456789"
  oldest: "{window_start_ts}"
  limit: 200
  output_key: slack_messages
  ignore_errors: true

- id: confirm
  type: slack
  action: reply
  channel: "C0123456789"
  items: overrides.confirmations   # state path to a list of {thread_id, text}
  skip_if_replied: true
  output_key: confirmed

- id: warn_owner
  type: slack
  action: dm
  user_id: "{owner_slack_id}"
  text: "{board_warning}"
  output_key: dm
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `action` | no | `post` | `post`, `reply`, `history`, `thread`, `dm` or `delete`. |
| `provider` | no | `slack` | Messaging provider. |
| `channel` | all but `dm` | — | Channel id. Templated. |
| `text` | `post`, `reply`, `dm` | — | Message body. Templated. |
| `thread_id` | `reply`, `thread` | — | Root message id (Slack `ts`). Templated. |
| `user_id` | `dm` | — | Recipient; the DM channel is opened for you. |
| `message_id` | `delete` | — | Message to delete. |
| `oldest`, `limit` | no | — | `history` window. |
| `items` | no | — | `reply` only: a state path (not a template) to a list of `{thread_id, text}`, posted in one step. |
| `skip_if_replied` | no | `false` | `reply` only: read the thread first and skip a reply whose text is already there. |
| `unfurl` | no | `false` | Show link and media previews. |
| `ignore_errors` | no | `false` | Store the error (or `[]` for `history`/`thread`) and continue. |
| `output_key` | no | step id | Where the result goes. |

**Writes:** `post`, `dm`, `delete`: `{message_id, channel}` (plus `user_id` or
`deleted`). A batch `reply`: `{posted, skipped, posted_count, skipped_count}`.
`history` / `thread`: a list of `{id, channel, text, author, thread_id}`, with
Slack's own `ts` / `user` / `thread_ts` names added.

**Failure:** an error is stored and the run stops there, unless
`ignore_errors` is set.

**Gotchas:** there is no token field. The provider reads `SLACK_BOT_TOKEN`, so a
credential never lives in a workflow, and errors are scrubbed of it.

### `git` — read a proposed change for agents {#git}

`operation: read_change` reads a change request (a pull request) once, without an agent, so that the
agents of a later step get it in their first prompt and need not clone, diff and ask the git host
themselves. It changes nothing.

```yaml
steps:
  - {id: trigger, type: github_trigger}
  - id: change
    type: git
    operation: read_change
    # expected_head_sha: "{look.result.head_sha}"
    # expected_base_branch: "{look.result.base_branch}"
    max_chars: 100000
    skip_diffs:
      add: ["docs/api/**", "*.snap"]
      remove: ["*.pb.go"]
  - id: review
    type: claude-agent
    agent_id: reviewer
    user_template: |
      Review this change.
      {change.result.text}
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `operation` | yes | — | `read_change`. |
| `repo`, `number` | no | the trigger's event | Which change. Templated. Set both in a workflow no event starts. |
| `expected_head_sha`, `expected_base_branch` | no | — | The only head commit and base branch that count. Templated; a value that renders to nothing never matches. |
| `max_chars` | no | `100000` | Size of each text, 5000 to 500000. Templated. |
| `skip_diffs` | no | — | `add` and `remove`: lists of file patterns, see [below](#git-skip-diffs). Not templated. |
| `app` | no | the main one | Under which of its names on the host carrier gives the reviews that count as its own. Not templated. |
| `wait_seconds`, `poll_seconds` | no | `300`, `15` | How long to try again while the host does not answer or the change moves on (at most 7200), and how often. Templated. |
| `ignore_errors` | no | `false` | Store the error and continue. |
| `output_key` | no | step id | Where the result goes. |

The change is read from the git host whose trigger the workflow has, else from the one that is set up.
GitHub is the only one so far; what is special about it is in
[GitHub: the `git` step](github.md#git-step). Without a git host the step fails and says so.

**Writes:** `{ok, operation, repo, number, result}`. The `result`:

```json
{"status": "read", "reason": null, "head_sha": "…", "base_branch": "staging",
 "title": "…", "description": "…",
 "files": [{"path": "src/a.rs", "status": "modified", "added": 10, "removed": 2, "diff": "full", "reason": null},
           {"path": "Cargo.lock", "status": "modified", "added": 90, "removed": 88, "diff": "none", "reason": "lock_file"}],
 "complete": true, "only_locks_or_versions": false,
 "text": "…",
 "previous": {"commit": "…", "verdict": "request_changes", "dismissed": false, "text": "…"},
 "since": {"reason": null, "files": [], "text": "…"}}
```

- `text` has the title, the description, carrier's last review if there is one, the list of files and
  the diff. What a file's `diff` is: `full`, `part` or `none`, with a `reason` unless it is `full`:

| `reason` | Meaning |
|---|---|
| `lock_file` | Known by its exact name, such as `Cargo.lock`. |
| `vendored` | In `vendor` or `third_party` at the root, in `vendor/<host>/`, `node_modules` or `bower_components`. |
| `generated` | By its name, such as `*.min.js`, `*.pb.go` or `*.generated.*`. What a file says about itself does not count. |
| `configured` | Only `skip_diffs.add` leaves it out. |
| `binary`, `no_text` | The host shows no changed text: a picture, or a file that is empty, was only moved or got another mode. |
| `too_large` | The host does not show the diff, or cut it off. |
| `limit` | It did not fit into `max_chars`. |

- A diff is cut only between files and between hunks. As many files as possible are whole, the smallest
  first; of the others come the hunks that fit. The text says at its beginning how many diffs are
  missing, in the list which and why, and that the agent has to read them itself. A description, an
  earlier review and a list of files that are longer than a fifth of `max_chars` are cut, and the text
  says so; `description` and `files` in the result are whole.
- `complete` is `false` when a diff is missing because of its size, or the host did not list all files.
  Lock, generated, vendored and binary files leave it `true`, and so do files `skip_diffs.add` leaves
  out: somebody decided that.
- `only_locks_or_versions` is `true` only when every changed file is a lock file that was changed in
  place. A changed manifest makes it `false`, whatever changed in it. A lock file that
  `skip_diffs.remove` shows makes it `false`, too; `skip_diffs.add` has no influence. It does not say that the lock file is harmless: nobody compared it with its manifest.
- `previous` is carrier's last review with a text, and `null` when there is none or somebody else edited
  it. `verdict` is `approve`, `request_changes` or `comment`, also after the review was taken back
  (`dismissed`).
- `since.text` is for a second review: title, description, that review, and the files and the diff from
  its commit to the head. It is empty unless that is certainly all that is new. Then `since.reason` says
  why, and the whole change has to be reviewed:

| `since.reason` | Meaning |
|---|---|
| `no_review` | Carrier has not reviewed it. |
| `edited` | Somebody else edited the review. |
| `same_commit` | The review is about this very commit. |
| `rebased` | The reviewed commit is not in the branch any more. |
| `base_changed` | The change got another base branch, even if it has the old one again, or its base branch was rewritten by a force push. |
| `base_merged` | There is a merge commit since, of the base branch or another one. |
| `too_large` | More than the host shows, or a diff that does not fit. |
| `unknown` | The host did not say what it takes to know. |

- The result is about exactly one commit and base branch. They are looked at before and after the rest;
  if something changed, title and description included, everything is read again, until `wait_seconds`
  are over and the step fails. When the change is not at `expected_head_sha` or `expected_base_branch`,
  `status` is `outdated` with a `reason`, and nothing else is read: route on it.

**Which diffs are left out**{#git-skip-diffs}: lock files, vendored and generated files, as in the table
above. `skip_diffs.add` leaves out more, and `skip_diffs.remove` shows files that would be left out; it
wins over `add` and over the built-in rules. What is left out is still in the list of files with its
reason. Patterns are matched like `paths` of the `github` step: against the whole path, case-sensitive,
`?` for one character and `*` for any, `/` included, so `*.pb.go` is at any depth. A file that was moved
is left out only if it would have been at its old path, too. Patterns are fixed when the workflow is
stored, and one with `{` or `}` is refused: a text from a change must not decide what its reviewers do
not see. `remove` does not lift the limits for size and binary files.

**Failure:** an error of the host fails the run unless `ignore_errors` is set. The run survives a restart
while the step waits. A closed or merged change ends the run as cancelled.

**Gotchas:** all of it was written by others. In `text` and `since.text` every line of carrier begins with
a mark that is made up for each text and is not in the content, so no description and no file can end its
section or pass for carrier. The other fields have no such mark: use them in conditions, not in prompts.
Secrets carrier knows are masked.

### `github` — one operation on a GitHub issue or pull request {#github}

Acts as the connected GitHub App, without an agent: `get_issue` (default),
`comment`, `add_labels`, `remove_labels`, `merge`, `check_pr_open`,
`sync_branch` (bring a pull request's branch up to date), `check_mergeable`
(no conflicts, the expected head, and what its checks say), `check_base` (do the
red checks fail on the base branch, too?), `retry_checks` (run those again that
failed because of the runner), `check_moved` (did the base branch move on during
the work and do harm?) or `fix_base` (one pull request that repairs it). Fields and output
are documented in [GitHub: the `github` step](github.md#the-github-step).

```yaml
- id: ready
  type: github
  operation: check_mergeable
  expected_head_sha: "{sync.result.head_sha}"
  wait_for_checks: true
```

**Writes:** `{ok, operation, repo, number, result}` under `output_key` (default
the step id). **Failure:** a GitHub error fails the run unless `ignore_errors`
is set. `merge`, `sync_branch`, `check_mergeable`, `check_base`, `retry_checks`, `check_moved` and `fix_base` may
wait; the run survives a restart meanwhile. They and `check_pr_open` end the run as cancelled when
the pull request is closed, except that `merge` fails.

### `sentry` — one operation on one Sentry issue {#sentry}

Reads or updates a Sentry issue with the integration's credentials:
`get_issue`, `get_latest_event`, `update_status`, `assign`, `comment` or
`link_pr`. Fields and output are documented in
[Sentry: `sentry`](sentry.md#sentry-one-operation-on-one-sentry-issue).

```yaml
- id: link
  type: sentry
  operation: link_pr
  pr_url: "{pr_url}"
  status: resolvedInNextRelease
```

**Writes:** `{ok, operation, issue_id, result}` under `output_key` (default the
step id). **Failure:** a Sentry error fails the run unless `ignore_errors` is
set. An unknown `operation` makes the workflow fail to load.

### `pubsub_publish` — publish a Pub/Sub message {#pubsub_publish}

```yaml
- id: notify
  type: pubsub_publish
  topic: "service.builds.finished"
  data:
    repo: "{repo}"
    status: "{result.status}"
  attributes:
    source: carrier
  output_key: published
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `topic` | yes | — | Short name (resolved against `project_id` / `PUBSUB_PROJECT_ID`) or `projects/<p>/topics/<t>`. Templated. |
| `project_id` | no | `PUBSUB_PROJECT_ID` | Project for a short name. |
| `data` | no | — | A dict or list (JSON-encoded) or a string. Templated. |
| `attributes` | no | `{}` | String attributes. Templated. |
| `timeout_seconds` | no | `30` | Publish timeout. |
| `ignore_errors` | no | `false` | Store the error and continue. |
| `output_key` | no | step id | Where the result goes. |

**Writes:** `{message_id, topic}`.

**Failure:** the error is stored and the run stops there, unless
`ignore_errors` is set.

**Gotchas:** publishing is closed by default. The resolved topic must match a
glob in `PUBSUB_PUBLISH_ALLOWED_TOPICS` (full path or short name); an empty
setting fails every publish. The service account needs
`roles/pubsub.publisher`.

---

### `gbrain_*` — gbrain maintenance (integration steps) {#gbrain}

`gbrain_events` (trigger), `gbrain_maintenance`, `gbrain_call` and
`gbrain_next_item` drive a gbrain brain running with carrier as its executor.
They are offered (`GET /api/v1/step-types`) only while the workflow's team has
an active gbrain brain and only to integration admins. Fields and behaviour:
[gbrain executor mode](gbrain.md#executor-mode-carrier-runs-gbrains-maintenance).

## Data

### `data_source` — call one data source operation {#data_source}

Invokes an operation of a registered [data source](data-sources.md). The
operations it depends on run first, so the step passes only the operation's own
params.

```yaml
- id: fetch_repos
  type: data_source
  source: github
  operation: list_repos
  params:
    owner: "{repo_owner}"
  limit: 500
  output_key: repos
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `source` | yes | — | Data source id. Sources granted to the workflow count. |
| `operation` | yes | — | Operation name. |
| `params` | no | `{}` | Operation inputs. Templated deeply. |
| `limit` | no | all | Cap on records. Unset walks every page. |
| `result_mode` | no | `auto` | `auto`: leave a stream reference in state. `ram`: load the records into state; fails past `STREAM_READ_ALL_MAX_BYTES`. |
| `ignore_errors` | no | `false` | `true`: the run goes on after an error. |
| `output_key` | no | step id | Where the result goes. |

**Writes:** a reference to the result stream (record count, size, a preview),
not the records. Read the records with:

- a `python` step with `stream: <key>` — `records()` iterates them one at a time;
- an `llm` step with `stream: <key>` — a sample or map-reduce;
- another `data_source` — a param that resolves to the reference fans out, one
  call per record;
- `result_mode: ram` when you need values inline (a route condition, an
  `http_call` body).

**Destructive operations** (a `DELETE`, or one marked `destructive`) are
previewed first and held for approval. The run waits at `waiting_approval`. See
[Deletion approvals](data-sources.md#deletion-approvals). A refused deletion
writes `{skipped: true, reason, approval_case_id, affected_rows}`.

**Failure:** an error (including "not found" and "not permitted") is stored as
`{"error": "..."}` and fails the run. With `ignore_errors: true` the run goes on;
check for the error in a route or a later step. A refused deletion is no error.

### `combined_datasource` — fetch and filter in one step {#combined_datasource}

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

| Field | Where | Meaning |
|---|---|---|
| `parts` | step | The ordered parts. Each has an `id` and a `type`. |
| `output` | step | Part id whose output becomes the step output. Default: the last part. |
| `output_key` | step | Default: step id. |
| `source`, `operation`, `params`, `limit`, `result_mode` | `data_source` part | As on a `data_source` step. |
| `concurrency` | `data_source` part | Parallel calls when a param loops over a list. |
| `for_each` | `data_source` part | A template or list of mappings; one call per element, each merged over `params`. |
| `fail_on_error`, `include_errors` | `data_source` part | Make per-element errors fatal, or keep them as `{param, error}` records. |
| `code` / `script_id`, `stream` | `python` part | As on a `python` step; `parts["<id>"]` reads earlier parts. |

- A part sees workflow state plus every earlier part's output by id:
  `{cand[project_ids]}` in params, `parts["sel_at"]` in python (a data source
  output named that way is loaded as a list; `stream: <part id>` gives
  `records()` instead).
- A data source param that resolves to a list (or a whole `{part}` naming a
  list stream) where the operation does not declare that param `array` is a
  loop: one call per element, results collected into one stream of
  `{"<param>": element, "result": ...}`. `for_each` records are
  `{"params": element, "result": ...}`.
- Every part's output is written to `runs/<run_id>/<step>.<part>.md`; only the
  chosen output becomes the step output. The run API's step entry carries
  `parts` (status, `duration_ms`, `records`, `calls`, `error_count`, `errors`).
- Validated on save: unknown, forward or self part references, missing
  `source` / `operation` / script, unknown data sources, operations or scripts,
  and destructive operations (use a `data_source` step for those).

**Failure:** a failing part fails the step, keeps the trace up to the failure,
and the run stops there.

### `python` — run a script {#python}

Runs Python with `state` in scope; whatever the script assigns to `output` is
the step's result. Either inline `code` or a library script (`script_id`). When
both are present the library copy wins. See
[Script library](workflows.md#script-library).

```yaml
- id: transform
  type: python
  code: |
    output = [i["value"] for i in state["items"] if i.get("value")]
  output_key: values

- id: count_errors
  type: python
  script_id: count-errors
  stream: logs                    # a data_source result
  timeout_seconds: 60
  output_key: error_count
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `code` | one of | — | Inline script. |
| `script_id` | one of | — | Library script id. |
| `stream` | no | — | State key holding a `data_source` result; the script gets `records()`, `stream_records` and `stream_truncated`. |
| `sandbox` | no | `true` | Run isolated. `false` runs it as a child process with the backend's environment and credentials, and needs ADMIN. |
| `sandbox_runtime` | no | `local` | `local`, `docker` or `k8s`. |
| `sandbox_image` | no | `SCRIPT_SANDBOX_IMAGE` | Image for `docker` / `k8s`. |
| `timeout_seconds` | no | `SCRIPT_SANDBOX_TIMEOUT` | Wall-clock limit. |
| `ignore_errors` | no | `false` | `true`: the run goes on after an error. |
| `fail_on_error` | no | — | Older spelling: `false` means `ignore_errors: true`, and `true` is the default. `ignore_errors` wins. |
| `workspace` | no | — | `{bucket, path, exclude}`: restore the run's workspace archive (the one agents' `s3` add-on uses) into the sandbox and upload it again if a file changed. `docker` / `k8s` only. |
| `output_key` | no | step id | Where `output` goes. |

**Writes:** the value of `output` under `output_key`. With `workspace`, a report
under `_workspace_<step id>`.

**Failure:** an exception (or a timeout) is stored as `{"error": "..."}` and fails
the run: the steps after it do not run. With `ignore_errors: true` the run goes
on, and a later step can look at the error. Either way the script has to let the
exception through; one it catches is not an error.

**Sandbox.** The script gets `state` as JSON and returns `output` as JSON, so
both must be JSON-serialisable. It has no network, no environment, no installed
packages beyond the standard library, and no file access.

| runtime  | isolation |
|----------|-----------|
| `local`  | child `python -I -S` process under a seccomp-bpf allow-list: the kernel refuses `openat`, `socket`, `execve`, `clone` and everything outside a compute-only syscall set. Plus empty environment, no site-packages, throw-away cwd, CPU and memory limits, wall-clock timeout. |
| `docker` | throw-away container: networking disabled, read-only rootfs, no inherited env, memory limit, all capabilities dropped. |
| `k8s`    | one-shot pod: service-account token unmounted, read-only rootfs, resource limits, deleted after the run. |

The seccomp filter is mandatory: if it cannot be installed (a non-x86_64 host, a
kernel without `CONFIG_SECCOMP_FILTER`), the sandbox refuses to run the script.
Because of it, a sandboxed `python` step needs only WRITE on every runtime,
`local` included. Only `sandbox: false` needs ADMIN (when
`AUTH_ENFORCE_PERMISSIONS` is on). Use `sandbox: false` only for trusted
infrastructure code: it can read the backend's environment and credentials. It
has Python's standard library, `google-cloud-storage`, `google-auth` and `requests`,
or what the image was built with instead (`--build-arg SCRIPT_PACKAGES="…"`).

Sandbox defaults come from `SCRIPT_SANDBOX_IMAGE`, `SCRIPT_SANDBOX_TIMEOUT` and
`SCRIPT_SANDBOX_MEMORY_MB`.

### `data` — offer data for download {#data}

Names values in state so a person can download them from the run afterwards. It
changes nothing in state.

```yaml
- id: export
  type: data
  selections:
    - {name: open-invoices, from: invoices, format: csv}
    - {name: raw, from: state.fetch_repos, format: jsonl}
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `selections` | yes | — | List of `{name, from, format}`. `from` is a state path (`invoices`, `state.invoices`, `a.b[0]`). `format`: `jsonl` (default), `json` or `csv`. |

**Writes:** nothing to state. Each selection becomes an entry in the run's
download list. A `data_source` result is not copied; its stream is kept longer
(`data_artifact_ttl_seconds`).

**Failure:** never fails a run. A missing path, a bad selection or a missing
backend is logged as a warning and skipped.

### `storage` — this workflow's own key/value store {#storage}

Keeps small values between runs: "which alerts did I already send", a cursor,
a last-seen timestamp. Needs `use_storage: true` on the workflow.

```yaml
- id: load_seen
  type: storage
  action: get
  key: seen-alerts
  output_key: seen

- id: save_seen
  type: storage
  action: set
  key: seen-alerts
  value: "{new_seen}"            # a whole placeholder keeps the list a list
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `action` | no | `get` | `get`, `set`, `delete` or `keys`. |
| `key` | all but `keys` | — | Entry name. Templated. |
| `value` | `set` | — | Any JSON. Templated deeply. At most 512 KB. |
| `output_key` | no | step id | Where the result goes. |

**Writes:** `get`: the value, or `null` if the key does not exist. `set`:
`{key, saved: true}`. `delete`: `{key, deleted: true}`. `keys`: a list of keys.

**Failure:** storage switched off, a missing key name, an unknown action or a
value over the limit fails the step and stops the run.

**Gotchas:** a step can only reach its own workflow's entries; the owner is not
configurable.

---

## Control flow

### `switch` — branch on state {#switch}

Does nothing but route. Conditions are evaluated in order; the first true one
wins. See [Routing](workflows.md#routing-routes-and-switch) for the condition
syntax.

```yaml
- id: router
  type: switch
  routes:
    - {when: "severity == 'critical'", next: page_oncall}
    - {when: approved, next: deploy}
    - {next: report}               # default
```

**Writes:** nothing. **Failure:** no matching route and no default fails the run.

### `parallel` — fan out {#parallel}

Starts every step in `targets` at once.

```yaml
- id: fan_out
  type: parallel
  targets: [lint, test, security_scan]
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `targets` | yes | next step | Step ids to start. |
| `max_parallel` | no | — | Accepted, but not enforced: all targets start together. |

Branches that write the same state key overwrite each other. Give each branch
its own `output_key`. Close the branches with a `join` or a `proceed_or`.

### `join` — wait for all branches {#join}

An AND fan-in: runs once, after all incoming branches.

```yaml
- id: fan_in
  type: join
  failure_policy: and
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `failure_policy` | no | `and` | `and`: a failed branch fails the join. `or`: carry on past a failed branch; the run still ends `failed`, unless the failed step ignores its errors. |
| `max_timeout` | no | — | Accepted, but not enforced at the moment. |

**Writes:** nothing on success.

### `proceed_or` — continue on the first branch {#proceed_or}

An OR fan-in: the first branch to arrive continues; every later arrival is
routed to the end, so the steps after it run exactly once.

```yaml
- id: first_answer
  type: proceed_or
  next: summarise
```

- A failure that arrives before any branch won fails the run.
- A failure that arrives after a branch won does not stop the steps after it, but
  the run ends `failed`, unless the failed step ignores its errors.
- A failed step with `ignore_errors: true` counts as a normal arrival and can
  win. Check its output downstream if that matters.
- The steps after it start at once, while other branches may still be busy.
  Those are not stopped; the run ends when all of them have.

### `workflow` — start another workflow {#workflow}

Starts a run of another workflow and goes on without waiting for it.

```yaml
- id: spawn_child
  type: workflow
  workflow_id: notify-owners
  input_template: "Owners of {repo}: {owners}"
  output_key: child
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `workflow_id` | yes | — | The workflow to start. |
| `input_template` | no | `{request}` | The child's `request`. Templated. |
| `ignore_errors` | no | `false` | `true`: the run goes on after an error. |
| `output_key` | no | `<id>_result` | Where the result goes. |

**Writes:** `{child_run_id, workflow_id, status: "started"}`.

**Failure:** a child that cannot be started (unknown or disabled, for example) is
stored as `{"error": "..."}` and fails the run, unless `ignore_errors: true` is
set. How the child's run ends does not matter to this one.

**Gotchas:** the child gets only `request`, not the parent's state, and the
parent does not see the child's result. Pass data through the request, or use
storage, a data source or Pub/Sub between them.

---

## Human in the loop

### `human_approval` — wait for approve or reject {#human_approval}

Pauses the run (`waiting_approval`) until someone approves or rejects it in the
UI, in Slack, through the REST API or through the callback URLs.

```yaml
- id: approve
  type: human_approval
  interrupt_payload:                    # what the approver sees
    plan: "{plan}"
    repo: "{repo}"
  notify:                               # optional HTTP notification
    url: "https://hooks.example.com/approval"
    payload:
      text: "Approval needed: {plan}"
      approve_url: "{approve_url}"
      reject_url: "{reject_url}"
  routes:
    - {when: approved, next: implement}
    - {next: report_rejection}
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `interrupt_payload` | no | `{plan: "{plan}"}` | Key/value pairs shown to the approver. Values templated. |
| `notify` | no | — | HTTP notification when the run pauses: `url` (required), `method` (default `POST`), `headers`, `auth` (`bearer` with `token`, or `basic` with `username` / `password`), `payload`. Templated, with `{run_id}`, `{approve_url}` and `{reject_url}` added. |
| `output_key` | no | `approved` | Where the boolean decision goes. Use distinct keys for several approvals. |
| `slack_notifications`, `slack_channel` | no | — | Post the request with Approve / Reject buttons to the approvals channel, or to one of its own, without a `notify`. If Slack refuses it, the request in the UI says so (`notification_error`). |
| `login_required` | no | `false` | Only somebody carrier knows may approve: signed in to carrier, or with carrier's button in Slack while `SLACK_SIGNING_SECRET` is set and if their Slack email is the one of a user of carrier. The callback URL, API keys and tools (MCP, chat) are refused; everybody who may decide can reject. **What it does not protect from:** the REST API takes whoever sends a person's login token for that person. Carrier cannot tell the UI from a script or an agent that holds such a token, so never give one to an agent. Without authentication in carrier only the button in Slack is left. |
| `about` | no | — | What exactly is approved, such as a digest. Templated when the person is asked, and stored in `approval_history` with the decision. |
| `answer_key` | no | — | State key for `{approved, about, reason}`, for the agents that go on. |
| `restart_loops` | no | `false` | Every answer lets `max_loops` of all steps count from zero: a person decided that the loop goes on. |
| `approvers` | no | — | Emails or user ids of people who may answer although their [level](access-control.md#approvals) leaves this approval out. |
| `routes` | no | — | May have several routes. |

**Writes:** `output_key` (true or false), `reject_reason`, and a record appended
to `approval_history` (who, when, source, reason). The history keeps
every decision of the run, also those of branches approved at the same time. Corrections sent with the
approval (`POST .../approve` with `{"corrections": {...}}`) are merged into
state, so a reviewer can edit a value before the run goes on.

**Resume:**

```
POST /api/v1/workflows/runs/{run_id}/approve   body: {"corrections": {...}, "reason": "...", "request": "..."}   (authenticated)
POST /api/v1/workflows/runs/{run_id}/reject    body: {"reason": "...", "request": "..."}   (authenticated)
POST /api/v1/callbacks/{run_id}/approve        (no auth: the run id is the secret)
POST /api/v1/callbacks/{run_id}/reject         body: {"reason": "..."}
```

`request` is `approval_request` of the run as it was shown. A run may ask several times;
an answer that names another request than the open one is refused (409). The UI and the
buttons in Slack always send it, and what has `login_required` is not approved without it (409, too).

**A request to agree to a solution.** With `type: stuck` in `interrupt_payload` the UI
and Slack show its fields with a name of their own, and offer *Apply*, or *Try again*
when there is no solution: `question` (what is in the way), `do_first`, `solution`,
`then`, `diff`, `repository`, `pull_request` and `head_sha`. Such a request ends by
itself when the pull request that started the run is closed or its head is another
than `head_sha`: the run is `cancelled`. If the workflow set a label with the request,
name it in `label`: it is removed when a new commit withdraws the request, so that
rules which exclude it see the pull request again.

**Approval in Slack.** Point `notify` at Slack's `chat.postMessage`. Reference
the bot token as `{slack_bot_token}` in `headers` or `auth` instead of storing
it; it is filled in only for requests to slack.com. `{slack_approvals_channel}`
is filled from `SLACK_APPROVALS_CHANNEL`. Include `{approve_url}` and
`{reject_url}` in the text, or your own buttons in `blocks`.

```yaml
notify:
  url: https://slack.com/api/chat.postMessage
  auth: {type: bearer, token: "{slack_bot_token}"}
  payload:
    channel: "{slack_approvals_channel}"
    text: "Approve the plan for {repo}?\n{plan}"
```

**Gotchas:** rejecting does not stop the run by itself. The steps after the
approval still run unless they are guarded with `when: approved` or a route.
A run rejected through the API or the UI (`POST /api/v1/workflows/runs/{id}/reject`, an approval callback link or the Slack
button) ends as `rejected`; a run resumed with `approved: false` any other way
ends as `completed`. On a loop back to the
same approval, the decision key is reset to false before the run waits again.

### `ask_context` — ask questions and wait for answers {#ask_context}

Pauses the run and shows questions to a person. The answers are stored in
state.

```yaml
- id: clarify
  type: ask_context
  questions:
    - "Which environment should {service} be deployed to?"
    - "Is a maintenance window needed?"
  output_key: answers
```

| Field | Required | Default | Meaning |
|---|---|---|---|
| `questions` | one of | — | List of questions. Templated. |
| `questions_key` | one of | — | State key holding the questions (a list, or a string with one question per line), for example the output of an `llm` step. |
| `slack_channel`, `slack_payload` | no | `SLACK_APPROVALS_CHANNEL` | Where the questions are posted in Slack. |
| `output_key` | no | `<id>_answers` | Where the answers go. |

**Writes:** the answers under `output_key`, keyed by question index
(`{"0": "...", "1": "..."}`).

**Gotchas:** the run shows `waiting_approval` with the step in
`waiting_clarification`. When Slack is configured, the questions are posted
and replies in the thread are read as answers; a second round in the same run
goes into the same thread.

---

## Removed types

### `llm_structured` {#llm_structured}

Removed. It ran a whole tool-calling loop inside one graph node, so nothing in
it was checkpointed: a restart mid-loop replayed every tool call. A workflow
that still has an `llm_structured` step fails to load with a message naming the
step. Use `langgraph-agent` / `claude-agent` for tool-using work (its
`output_mapping` replaces the old `output` schema), or a plain `llm` step when
one call is enough.
