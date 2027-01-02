# Agents

An **agent definition** is a stored role: a prompt, a model, the tools and
data it may use, and where it runs by default. Workflow steps of type
`langgraph-agent` or `claude-agent` refer to it by `agent_id` (see
[the node reference](nodes.md#agent)). One definition can be used by many
workflows; a step may run it somewhere else or with other add-ons without
changing the definition.

Agents are managed with `POST/GET/PUT/DELETE /api/v1/agents`, the management
MCP (`create_agent`, `update_agent`, …) and the UI.

## Fields

| Field | Meaning |
|---|---|
| `id` | Unique id. Steps reference it as `agent_id`. |
| `name` | Display name. |
| `description` | What the agent is for. Shown in the UI and given to the dynamic-workflow dispatcher, which picks agents for jobs by it. **Not** sent to the agent. |
| `roles` | What the agent can work as, such as `[reviewer, tester]`. Workflows that ask for a role find it by them. See [Roles](#roles). |
| `managed_by` | `integration:<name>` on an agent an integration [ships](integration-packs.md#setups), else `null`. Set by the server only. |
| `builtin` | Comes with carrier. Set by the server only. See [the built-in agents](#the-built-in-agents). |
| `capabilities` | `{git: read}` or `{git: write}` on built-in agents: they get the tools of the git integration that is configured, not of a server named here. Set by the server only. |
| `default_runtime` | Where the agent runs: `local`, `docker`, `k8s`, `runner` or `pool`. See [Runtimes](#runtimes). Default `local`. |
| `protocol` | How carrier talks to the agent process: `http-poll` (the pi-cloud-agent HTTP API, the default) or `acp` ([Agent Client Protocol](acp-agents.md) through acp-web-proxy). `runner` and `pool` agents are always `acp`. |
| `acp_agent` | ACP only: which agent of the proxy's config to launch (`claude`, `codex`, `pi`, …). Empty: the proxy's default agent. |
| `runner_id` | `runner` runtime: the [connected machine](acp-agents.md#runners-agents-on-users-machines). |
| `pool_id` | `pool` runtime: the [runtime pool](agent-pools.md). |
| `agent_input` | Configuration sent to the agent on every run. See [agent_input](#agent_input). |
| `image` | `docker` runtime: the image to run. A step may override it with `image_override`. |
| `health_timeout` | `docker` runtime: seconds to wait for `/health` after the container starts. Default 300. |
| `helm_chart`, `helm_values` | `k8s` runtime: chart reference (`oci://…` or a path) and `--set` overrides. Setting or changing them needs ADMIN. |
| `addons` | What the agent may reach: MCP servers, bash tools, data source operations, a persistent workspace. See [Add-ons](add-ons.md#agent-add-ons). |
| `brain_access` | Shared memory clearance: `none` (default), `read` or `write`. See [gbrain](gbrain.md). |
| `max_concurrency` | Most steps this agent works on at once, wherever it runs, across all workflows and users. `null`: no limit. See [Concurrency limits](#concurrency-limits). |
| `visibility`, `team_id` | Sharing, like every owned resource. See [Access control](access-control.md#ownership-and-visibility). |

## Roles

A `dynamic` step can ask for a [role](nodes.md#dynamic-roles) instead of naming an agent.
An agent has the roles in `roles`; one whose id is the name of a role has that role,
too. When several fit, carrier takes the first by this order:

1. agents people made before shipped ones;
2. the role the workflow lists first;
3. agents that declare the role before those that are only called like it;
4. agents of the workflow's owner before those of nobody;
5. by id.

A workflow with an owner does not use agents of other people, nor public agents
without an owner: everybody who may write could change what those do. To use such
an agent anyway, name it in the workflow without a role, or let the workflow's owner make
their own.

A workflow names an agent for when nobody has the role (`agent_id`). If that is a
[built-in one](#the-built-in-agents), it comes before other shipped agents, and after those of
people. Otherwise a built-in agent is never found by its role.

## The built-in agents

Three agents for work on code come with carrier. They know no particular git host and replace
`github-coder` and `github-reviewer`, which earlier versions shipped.

| Agent | What it does | Roles | Git |
|---|---|---|---|
| `carrier-coder` | Repairs a change request on its own branch: the smallest fix at the cause, and no check is loosened | `coder` | write |
| `carrier-validator` | Judges a change request as a whole: does it do what it says, do the tests prove it, does what depends on it still fit | `reviewer`, `validator` | read |
| `carrier-bug-spotter` | Looks for bugs in the lines that changed, tries to refute each, and fails the change only for one that has to be fixed | `bug-spotter` | read |

**When they are there.** Carrier creates them as soon as a git integration (today: the GitHub
App) is configured, and when a [setup](integration-packs.md#setups) needs them. A super admin can
do it without an integration: `POST /api/v1/agents/builtin/open`. They do nothing until a workflow
uses them. Nobody can create an agent with one of these ids, by whatever way (422). One you made
before they were reserved stays yours, to use, change and delete; carrier then does not create its
own, and says so in the log.

**Who sees them.** Super admins only, like everything an
[integration ships](integration-packs.md#who-sees-it). The workflows of an integration's pack may
use those they name. A super admin may share one like an agent of their own; whoever may use
`carrier-coder` can then have it write to the repositories of the App. An agent that
answers as the engine of the carrier chat never has its git tools there.

**What is yours and what is carrier's.** Name, description, roles, prompt (`system_prompt`) and
`capabilities` belong to carrier and change with its version; a `PUT` with another text for them is
refused (422), one that leaves them out keeps them. Everything else is yours and stays through every
update and restart: runtime, model, the other keys of `agent_input`, limits, add-ons, owner. Put rules
of your own into `agent_input.additional_instructions`; carrier adds them after its prompt. The
agents cannot be deleted.

**Tools.** `git: read` and `git: write` become the MCP server `github` with the
[tools and permissions](github.md#agent-access-levels) the agents shipped before had. A step's
`mcp_access` narrows them, and an add-on for the same server does not widen them. Without a
configured App, without that server in `MCP_INTEGRATIONS`, without `MCP_BROKER_ENABLED=true`, or when
the step denies the server, the agent does not start, and the step says what is missing. The same goes
for a server `github` without `auth: github_app`: the repositories a step allows limit only the App.

Without a runtime of its own such an agent runs on the workflow owner's runtime in a dynamic step,
like the default agent.

Coming from `github-coder` and `github-reviewer`? See
[moving to the built-in agents](integration-packs.md#move-to-built-in).

## The built-in default agent

Every carrier has a general-purpose agent, `carrier-default` ("Default agent"). It
is created at startup and put back as carrier defines it on every start, so it
cannot be edited, shared or deleted (the API answers 403). It names no provider
and no model: a general-purpose role that runs wherever it is placed.

- A static agent step can use it like any agent and pick its runtime with the
  step's `runtime`. Without one it runs inside carrier, on its configured LLM.
- A `type: dynamic` step offers it to the meta-agent as the **lowest-priority**
  agent: listed last in the roster and used only for a job no agent of the
  pool fits. Turn that off with `default_agent: false` on the step. With the
  fallback on, an empty `agent_pool` is valid: every job goes to the default agent.
  The fallback runs on the **workflow owner's runtime**: the owner's first
  online machine (its default ACP agent), else the owner's first runtime pool
  with a member online, else inside carrier. A run records no user who started
  it, so this is the workflow's owner. An ownerless workflow (an integration's
  default workflow) runs it inside carrier.
- To run it elsewhere in a dynamic step, list `carrier-default` in the
  `agent_pool` yourself with the `runtime` you want; that entry is used as written.

`GET /api/v1/agents` lists it last, with `builtin: true` and `can_edit: false`.

`GET /api/v1/agents?view=summary` leaves out `agent_input`, `helm_values` and
`addons`. `GET /api/v1/agents/types` lists the runtimes,
`GET /api/v1/agents/tools` the tools an agent can be granted
(`AGENT_TOOLS`), `GET /api/v1/agents/mcp-integrations` the MCP servers
(`MCP_INTEGRATIONS`). A `PUT` that omits `addons`, `brain_access` or
`max_concurrency` keeps the stored value.

### Roles

`roles` says what an agent is good for. An agent can be given the roles on the list that super admins keep
(section `agents` of `/api/v1/settings`); it begins with `coder`, `reviewer`, `validator`, `bug-spotter`, `researcher` and
those in use. An agent keeps a role that is taken off the list.

### agent_input

A `PUT` replaces `agent_input` as a whole: a key that is left out is gone. A client that shows only some
keys has to send the others back as it got them.

`agent_input` is passed to the agent whole, as `agent_config.extra`. Some keys
are also read by carrier:

| Key | Used for |
|---|---|
| `system_prompt` | The agent's system prompt. Carrier appends to it: a compression instruction, an *Output Protocol* section when the step has an `output_mapping`, and a shared-memory section when the agent has gbrain access. How an ACP agent gets it: [System prompt](acp-agents.md#system-prompt). |
| `additional_instructions` | [Built-in agents](#the-built-in-agents) only: your own rules, added after carrier's prompt. |
| `model` | The model, for every kind of agent. A `model` in `acp_config_options` or `claude_code_options` is moved here when the agent is saved. |
| `llm_provider` | Name of an entry in `LLM_INTEGRATIONS`. Carrier adds its `llm_base_url` and `llm_api_key_env` to `extra`. With the credential broker on, `llm_base_url` is carrier's `/llm-proxy/<name>`, and an agent without a `model` that carrier starts itself gets the provider's `default_model`. Default: `LLM_PROVIDER`. |
| `compression_level` | Output compression instruction; a step's `compression_level` wins. Default `none`. |
| `workspace_exclude` | Tar patterns kept out of a runner's workspace upload ([s3 add-on](add-ons.md#s3)). |

ACP agents read more keys (`acp_cwd`, `acp_session_mode`,
`acp_config_options`, `claude_code_options`, `reject_tool_kinds`,
`blocked_commands`, `runner_wait_s`, `pool_grace_s`, …);
they are listed in [ACP agents](acp-agents.md#agent-options).

## Runtimes

`local`, `docker` and `k8s` run the same program —
[pi-cloud-agent](https://github.com/comtihon/pi-cloud-agent), the pi coding
agent behind an HTTP server — so a workflow behaves the same on a laptop as in
a cluster. Only the packaging differs. `runner` and `pool` run an ACP agent on
a machine that connected to carrier.

| Runtime | How the agent is started | Configured by |
|---|---|---|
| `local` | child process of the backend on a free localhost port | `LOCAL_AGENT_DIR` (a pi-cloud-agent checkout), `LOCAL_AGENT_COMMAND` (default `node src/server.js`) |
| `docker` | container on a random host port | `image` on the definition, `DOCKER_REGISTRY_*` for private registries |
| `k8s` | Helm release in `AGENT_NAMESPACE` | `helm_chart` / `helm_values`, `AGENT_SERVICE_ACCOUNT`, `AGENT_HELM_CHART_ALLOWLIST` |
| `runner` | nothing is started: the step runs on a machine connected with acp-web-proxy | `runner_id`, `acp_agent` — see [ACP agents](acp-agents.md) |
| `pool` | the run's member of a runtime pool (a runner agent) | `pool_id` — see [Runtime pools](agent-pools.md) |

`local` needs `LOCAL_AGENT_DIR`. There is no in-process agent to fall back
on: a step whose runtime resolves to `local` without it fails with a
configuration error. Definitions from before this change (`default_runtime:
local` used to mean the old inline LangGraph agent) need switching to `k8s`.

`k8s` refuses a chart outside `AGENT_HELM_CHART_ALLOWLIST` (when the list is
set) and drops `helm_values` keys that set identity, mounts, env, privileges
or placement. With the script sandbox in a namespace of its own, agents need
one too: [Namespaces for scripts and agents](deployment.md#namespaces-for-scripts-and-agents).

**Per-step runtime and add-ons.** A step (or an `agent_pool` entry of a
dynamic step) may run the agent elsewhere and with other add-ons, without
changing the definition:

```yaml
- id: fix
  type: claude-agent
  agent_id: coder
  runtime: {kind: runner, runner_id: r-laptop, acp_agent: claude}
  # or {kind: docker} / {kind: k8s} / {kind: pool, pool_id: team-machines}
  addons:
    - {type: mcp, servers: {github: true}}
```

`runtime.kind` is `default` (the agent's own), `local`, `docker`, `k8s`,
`runner` (needs `runner_id`; `acp_agent` empty = the machine's default agent)
or `pool` (needs `pool_id`). Step add-ons replace the agent's add-on of the
same type; `datasource` add-ons are merged by `source_id`. The older
`runtime_override: local | docker | k8s` still works, but it does not move a
`runner` or `pool` agent off its machine; `runtime` does.

## How an agent step runs

1. Carrier loads the definition by `agent_id` and applies the step's
   `runtime` / `addons`.
2. It builds the input from the workflow state with `input_mapping`. When the
   step runs again in a loop, the previous attempt's input and output are added
   as `previous_task`; answers to the agent's questions are added as
   `clarification_context`.
3. It builds `agent_config`: system prompt, model, granted tools and MCP
   servers, credentials, `extra` (= `agent_input`), step `env_vars`, and the
   fields the step's `output_mapping` expects.
4. When the agent or its machine has a [concurrency limit](#concurrency-limits),
   the step waits for a slot of each. Then the step's `on_start_publish` hook fires.
5. **`http-poll`:** carrier spawns the agent, sends `POST /start`, then polls
   `GET /poll` every `AGENT_POLL_INTERVAL_SECONDS` (default 10) until it
   reports `finished` or `failed`. Progress messages go into the run state as
   they arrive. If the agent reports `idle` (it lost the task), carrier asks
   the meta-LLM whether the task is in fact done, and otherwise sends the task
   again, up to `AGENT_MAX_LOOPS` (default 3) times. On `k8s` the pod may be
   kept warm for later steps of the same run; otherwise it is terminated.
   **`acp`:** see [ACP agents](acp-agents.md#how-an-acp-step-runs).
6. The raw output goes through the same post-processing for both protocols:
   structured fields are extracted, the optional meta-LLM gate
   (`success_criteria` / `fail_criteria`) checks it, and `output_mapping` or
   `output_key` writes it into the workflow state. If the agent ends with
   questions instead of an answer, the run pauses for a human (or, with
   `questions_mode: return`, the step returns them).

A carrier restart does not lose a running step: an `http-poll` step finds its
container again and keeps polling; an ACP step re-attaches to its connection.

### Agent HTTP protocol (`http-poll`)

Carrier calls the agent:

```
GET  /health    → 200 when ready
POST /start     {run_id, task_id, input, callback_url, agent_config} → 2xx
GET  /poll      → {status: working|finished|failed|idle, outputs: [...]}
POST /terminate
```

`outputs` entries have a `type`: `progress` (`content.message`) or `final`
(`content` is the raw output).

`agent_config` carries `system_prompt`, `model`, `tools`, `blocked_commands`,
`mcp_servers`, `credentials`, `extra`, `env_vars` and
`expected_output_fields`, plus grants (`callback_grant`, broker grants) when
they are configured.

### Callbacks

The agent may also call the backend (no user token; see *callback grants*
below):

```
POST {callback_url}/api/v1/runs/{run_id}/agent/output    {output: {...}}
POST {callback_url}/api/v1/runs/{run_id}/agent/progress  {message: str}
POST {callback_url}/api/v1/runs/{run_id}/agent/question  {question, options?}
GET  {callback_url}/api/v1/runs/{run_id}/agent/input     (long-poll for the answer)
```

The UI (or a test client) answers with `POST /api/v1/runs/{run_id}/agent/reply
{answer}`. A progress message starting with `__token__:` carries live token
counts (`__token__:{"input_tokens":N,"output_tokens":N,"total_tokens":N}`);
carrier stores it as `_live_token_usage_<step>` in the run state instead of
showing it as progress.

**Callback grants.** With a signing key, each step gets a signed
`callback_grant` in `agent_config`, which the agent sends as its bearer on the
routes above. While `AGENT_CALLBACK_GRANT_REQUIRED` (or
`AGENT_IDENTITY_REQUIRED`) is off, an agent that sends no grant is still
accepted — unless a grant was already presented for the same run step.

| Variable | Default | Meaning |
|---|---|---|
| `CALLBACK_GRANT_SIGNING_KEY` | falls back to the datasource grant key | signs callback grants; secret |
| `CALLBACK_GRANT_TTL_SECONDS` | `86400` | callback grant lifetime |
| `AGENT_CALLBACK_GRANT_REQUIRED` | `false` | refuse agent callbacks without a valid grant |

Agent identity (pod tokens, runner device keys) is described in
[Deployment → Zero-secret deployment](deployment.md#zero-secret-deployment).

## Credentials

What an agent gets in `agent_config.credentials`:

- the API key of every configured LLM integration (`LLM_INTEGRATIONS`), under
  its env name — or, with the credential broker on, a grant and a base URL
  pointing at carrier's LLM proxy instead of the key;
- the backend config keys listed in `AGENT_FORWARDED_CONFIG_KEYS` (empty by
  default);
- nothing that a tool in `AGENT_TOOLS` claims: a tool's secrets travel only
  with that tool, to agents granted it.

A step's `env_vars` sets environment variables of the spawned agent:

```yaml
env_vars:
  - {name: LOG_LEVEL, value: debug}
  - {name: SENTRY_TOKEN, from_config: SENTRY_AUTH_TOKEN}   # must be in AGENT_FORWARDED_CONFIG_KEYS
```

`from_config` works only for keys in `AGENT_FORWARDED_CONFIG_KEYS`; others are
dropped with a warning. `GET /api/v1/llm/config/keys` lists the names (never
values) of credential-like keys that are set.

**GitHub App tokens.** A tool env var declared `{"github_app": true}` is
filled with a GitHub App installation token minted when the step starts (valid
one hour). A step's `github_repositories` (`owner/name` or `name`) narrows
the token to those repositories; the same list narrows brokered GitHub MCP
servers that use `auth: github_app`.

Agents on a [runner](acp-agents.md#isolation) get none of this: no step env,
no backend keys, no tool secrets, no raw MCP tokens.

## Concurrency limits

How much runs at once can be limited in three places. Each limit counts **every
workflow of every user** (private ones included) on every carrier replica, and
has a queue of its own: first come, first served. Nothing fails because of a limit.

A run passes the stages in this order:

| Stage | Key | Counts | Set with |
|---|---|---|---|
| Workflow | `workflow:<id>` | runs of the workflow | `WorkflowDefinition.max_concurrency` (`POST`/`PUT /api/v1/workflows`) |
| Agent | `agent:<id>` | steps this definition works on, wherever it runs | `AgentDefinition.max_concurrency` (`POST`/`PUT /api/v1/agents`; MCP `create_agent` / `update_agent`, `0` clears) |
| Runtime | `runner:<runner_id>:<acp_agent>` | steps on one agent of a connected machine | `Runner.agent_concurrency`: `PATCH /api/v1/acp/runners/{id} {"agent_concurrency": {"claude": 1, "codex": null}}` (merged; `null`/`0` removes), MCP `update_runner_concurrency` |

Limits are integers from 1; without one the stage counts nothing. In a `PUT`,
leaving `max_concurrency` out keeps the stored value and `null` clears it.
Lowering a limit stops nobody.

`/api/v1/concurrency/limits` lists, creates, changes and deletes limits of all three
kinds ([HTTP API](api.md)); MCP `list_concurrency_limits`, `set_concurrency_limit`,
`delete_concurrency_limit`. Changing one takes the rights to edit the item it is set
on. Each entry says where the limit comes from (`source`), who holds slots and
who queues. Runs of workflows the caller cannot see are counted but `hidden`.
`GET /api/v1/agent-runtimes/concurrency[?key=]` (MCP `list_agent_concurrency`)
shows the agent and runtime stages only.

A step that waits for a machine keeps the slot of its agent, and its run the slot of
the workflow. It never holds a machine while it waits for anything else, so a
scarce machine is not blocked and two runs cannot wait for each other.

**Pools.** The limit of a [pool](agent-pools.md) agent holds for the pool as a whole;
each member machine has its own.

**Machines from a [definition repository](definition-repos.md)** get their limits from git. For
them the lowest value counts: the machine's, or `max_concurrency` of any agent
definition that uses the same agent there.

### Who gives a slot up

- A run that waits for a person or for [quota](workflows.md#usage-limits-and-credits-fail_on_quota)
  gives the slot of its workflow up and queues again when it goes on. While a
  detached agent works, the run keeps it.
- A step whose ACP agent asks a question mid-turn gives the slots of its agent and its
  machine up while it waits, and queues for them again when the answer comes. Its
  run goes on executing and keeps the slot of the workflow. The step also tells the
  quota queue the runtime answered, so runs parked on it are released.
- A step parked on a usage limit gives its slots up and queues again before it resumes.
- A run started by a run of the same workflow that is still at work (`parent_run_id`)
  does not queue for the workflow: the first may be waiting for it.

### While something waits

The run state carries `_queue_wait_<step>`: `{stage, key, limit, position, holders,
since, agent_id}`, with `stage` `workflow`, `agent` or `runtime` and `position` from 1.
A run that waits for its workflow has it at the step it will go on with, without
an `agent_id`. Its status is `running`, but none of its steps has started. It can be
terminated like any other.

### Restarts

Slots are leases in MongoDB (`agent_runtime_leases`, one document per key,
single-document atomic updates). Holders renew them; one that is not renewed for
`AGENT_CONCURRENCY_TTL_S` (two minutes) is free, so a crashed replica releases its
slots. Work that is found going on after a restart takes its slot back, even if that
briefly exceeds the limit, and whoever queued keeps the place.

### Upgrading from one queue per runtime

Before there were separate queues, a step on a machine had one, under the lowest of the
machine's limit and `max_concurrency` of every agent definition using the same agent
there. On its first start this version copies that value to `agent_concurrency` of each
machine, so nothing runs more in parallel than before. The copies are marked in
`source.copied_from` until somebody changes them. Raise or delete those that were only
meant for one agent definition. The limit of a pool agent used to hold on
every member machine separately and now holds for the pool.

While replicas of the version before are still running, they ignore workflow limits, and
a workflow saved through one of them loses its limit.

## Usage limits

An agent that runs out of quota or credits mid-step fails the run, or parks it
until the quota is back: the workflow's `fail_on_quota` decides
([Workflows → Usage limits and credits](workflows.md#usage-limits-and-credits-fail_on_quota)).
How ACP agents report limits: [ACP agents → Usage limits](acp-agents.md#usage-limits).

## Runners and runtime pools

Agents on users' machines (runners), runner versions and auto-update are on
[ACP agents](acp-agents.md). Sharing a set of runner agents with a team is on
[Runtime pools](agent-pools.md).

## Two images: `slim` and `full`

The backend ships as two images built from the same `Dockerfile`:

| tag | contains | `local` runtime |
|---|---|---|
| `ghcr.io/comtihon/ai-agents-carrier:latest` / `:vX.Y.Z` | the backend alone | unavailable |
| `ghcr.io/comtihon/ai-agents-carrier:latest-full` / `:vX.Y.Z-full` | the backend plus [pi-cloud-agent](https://github.com/comtihon/pi-cloud-agent) and a Node runtime | ready — `LOCAL_AGENT_DIR` is preset to `/opt/pi-cloud-agent` |

The unsuffixed tags stay slim, so an existing deployment keeps resolving to the
image it always did; moving to `full` is a deliberate change of tag.

Builds of the `staging` branch, for trying a version before its release, are
`:staging` and `:vX.Y.Z-staging.N` (`-full` likewise). Neither image contains a
compiler; the build fails if one gets in.

`full` copies the agent out of the published `ghcr.io/comtihon/pi-cloud-agent`
image rather than rebuilding it, so the two cannot drift. Pin a different one
with `--build-arg PI_AGENT_IMAGE=ghcr.io/comtihon/pi-cloud-agent:v0.1.5`.

```bash
docker build -t carrier:slim .                  # slim is the default target
docker build -t carrier:full --target full .
```

**What `full` costs you.** The agent stops being isolated. On `docker` and `k8s`
it gets its own container, its own service account and its own filesystem; run
as `local` it is a child process of the backend, sharing the backend's pod,
filesystem, environment and service-account token. Agents run model-authored
code, so that is a real loss of containment. Use `full` where not needing a
registry, a chart or cluster permissions at run time is worth it; prefer `k8s`
or `docker` otherwise.

`full` carries Node, the agent and its `git` / `ripgrep` / `jq` helpers. It does
not carry the agent image's heavier tooling (`gcloud`, `kubectl`, `gh`, `uv`,
`semble`, `graphify`), so an agent granted one of those through `AGENT_TOOLS`
needs the `docker` or `k8s` runtime.

## Example

```yaml
id: researcher
name: Researcher
description: Reads the codebase and answers questions about it.
default_runtime: docker
image: ghcr.io/comtihon/pi-cloud-agent:latest
health_timeout: 300
agent_input:
  system_prompt: "You are a research agent with access to bash and code-search tools."
  model: claude-opus-4-7
  max_tokens: 8096
addons:
  - {type: mcp, servers: {github: true}}
  - {type: tools, tools: {github: true}}
brain_access: read
max_concurrency: 3
```

```bash
curl -X POST https://carrier.example.com/api/v1/agents \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d @researcher.json
```
