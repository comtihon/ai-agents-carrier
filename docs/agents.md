# Agents

Agents are registered persistent definitions that `langgraph-agent` / `claude-agent` steps look up by `agent_id`. Each definition stores the runtime type, Docker image, and the `agent_input` dict (system prompt, model, tools, etc.) forwarded to the agent on every run.

**Runtimes.** All three run the same agent — [pi-cloud-agent](https://github.com/comtihon/pi-cloud-agent), the pi coding agent behind an HTTP server — so a workflow behaves the same on a laptop as in a cluster. Only the packaging differs:

| runtime  | how the agent is started | configured by |
|----------|--------------------------|---------------|
| `local`  | child process of the backend on a free localhost port | `LOCAL_AGENT_DIR` (a pi-cloud-agent checkout), `LOCAL_AGENT_COMMAND` |
| `docker` | container, random host port | `image` on the definition, `DOCKER_REGISTRY_*` for private registries |
| `k8s`    | Helm release in `AGENT_NAMESPACE` | `helm_chart` / `helm_values`, `AGENT_SERVICE_ACCOUNT` |

`local` needs `LOCAL_AGENT_DIR` set — there is no in-process agent to fall back on, and a step whose runtime resolves to `local` without it fails with a configuration error rather than running something different from production. Definitions written before this — `default_runtime: local` was the old inline LangGraph agent — need switching to `k8s`.

## The built-in default agent

Every carrier has one agent of its own, `carrier-default` ("Default agent"). It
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

## Runners: agents on users' machines

A **runner** is [acp-web-proxy](https://github.com/comtihon/acp-web-proxy) on a
machine carrier cannot reach (a laptop, a VM behind NAT), offering the coding
agents installed there (Claude Code, Codex, Gemini CLI) to carrier, or running
in one of its container images (below). Ask Claude
Code *"install acp-web-proxy and connect it to https://carrier.example.com"*, or
run:

```bash
npx -y github:comtihon/acp-web-proxy install https://carrier.example.com
```

The machine shows an **approval number**; a signed-in user with WRITE (and one
of `ACP_RUNNER_ENROLL_ROLES`, when set) enters it in carrier-bridge (Runners →
Approve device), sees the machine's details and approves. The approver owns the
runner (private by default) and the agent definitions created for it
(`default_runtime: "runner"`, `runner_id`, `protocol: "acp"`, `acp_agent`). Only
someone who can see a runner can point an agent at it. Deleting the runner
revokes its credential at once.

The runner dials carrier (`/api/v1/acp/runners/connect`) and reconnects with
backoff; a step waits up to `ACP_RUNNER_WAIT_S` for it to come online, and a
step running on it survives socket drops (replay) and carrier restarts
(re-attach). Each step runs in `<runner workspace>/<run_id>` unless the agent
sets `agent_input.acp_cwd`. Live runner sockets are held in memory: serve
runners from a single replica. On Cloud Run, an old instance stays up after a
deploy for as long as a runner's websocket is open. The *instance takeover*
sends the runners to the new instance: the old one closes their sockets with
4000 (acp-web-proxy reconnects) and exits, and the new one re-attaches its
runner steps (see [Deployment: one serving instance](deployment.md#one-serving-instance-instance-takeover)).

### Claude Code and Codex in a container

acp-web-proxy ships two agent images, documented in
[acp-web-proxy docs/images.md](https://github.com/comtihon/acp-web-proxy/blob/main/docs/images.md):

| Image | Dockerfile | Agent (`acp_agent`) |
|---|---|---|
| Claude Code via `claude-agent-acp` | [`images/claude/Dockerfile`](https://github.com/comtihon/acp-web-proxy/blob/main/images/claude/Dockerfile) | `claude` |
| Codex via `codex-acp` | [`images/codex/Dockerfile`](https://github.com/comtihon/acp-web-proxy/blob/main/images/codex/Dockerfile) | `codex` |

Use them in either of two ways:

- **As a runner** (dial-out; Cloud Run, a VM, any host carrier cannot reach):
  enroll once with `install <carrier url> --no-service --updates off`, approve
  the number as above, then start the container with `run`. The runner's home
  (`/var/lib/acp-web-proxy`: config, credential, device key) must survive
  restarts — a volume, or the three files mounted as secrets.
- **As the image of a `protocol: "acp"` agent** on the `docker` or `k8s`
  runtime: the image's default command serves the agent at `/acp` behind the
  `ACP_PROXY_TOKEN` carrier sets when it spawns the container.

Logins are passed as environment at run time, never baked in: for Claude Code
`CLAUDE_CODE_OAUTH_TOKEN` (a Claude subscription, from `claude setup-token`,
valid about a year) or `ANTHROPIC_API_KEY`; for Codex `CODEX_API_KEY` /
`OPENAI_API_KEY`, or a ChatGPT login kept in a persistent `CODEX_HOME`. A
subscription that runs out of quota parks the step (`waiting_for_quota`) until
the reset. A container loses its files on restart, so give such an agent the
**s3** addon below to keep the step workspace between turns.

Addons on a runner agent:

- **s3** — the same workspace a pod agent gets
  (`gs://<bucket>/<path>/workspace.tar.gz`): carrier signs a GET and a PUT URL
  for it and passes them in `_proxy/launch` `config.workspace`; the proxy
  restores the step directory before the agent starts and uploads it after
  every turn (acp-web-proxy ≥ 0.3, *Workspace sync*). The machine needs no
  bucket access. Signing needs a credential that can sign — under Workload
  Identity, `roles/iam.serviceAccountTokenCreator` for the backend's service
  account on itself; without it the step runs unsynced and says so in its
  progress. `agent_input.workspace_exclude` (tar patterns) keeps files out of
  the upload.
- **datasource** — works; the machine is handed `BASE_URL/mcp/datasources`
  (not the cluster-internal callback address) with the scoped grant.
- **mcp** — HTTP/SSE servers work when their URL is reachable from the
  machine. Stdio servers are dropped by the proxy's default runner policy
  (`allow_stdio_mcp: false`).
- **tools** — the grant reaches the agent in `_meta.carrier.tools`, which only
  pi-carrier-agent reads; tool secrets are never sent to a machine, nor are
  backend credentials or step `env_vars`.

**Isolation.** Grants are scoped per agent definition inside carrier — a step
gets only its own agent's MCP servers and data source operations — but every
agent on one machine runs as the same OS user, with a shell and with that
user's own local MCP configuration. Treat a machine as one trust domain: what
is granted to one agent on it (data source grants, MCP bearer tokens) and what
the user configured locally is reachable by every agent that runs there. Put
agents that must not share access on different machines. Details:
[acp-web-proxy docs/runners.md](https://github.com/comtihon/acp-web-proxy/blob/main/docs/runners.md#isolation-between-agents-on-one-machine).

Runners need `/mcp/datasources` reachable at `BASE_URL`: its host is accepted
alongside the callback address, so the static `MCP_DATASOURCES_API_KEY` (all
sources) is usable wherever `BASE_URL` is — keep it secret accordingly. Protocol and enrollment details:
[acp-web-proxy docs/runners.md](https://github.com/comtihon/acp-web-proxy/blob/main/docs/runners.md).

### Runner versions (acp-web-proxy updates)

Carrier decides which acp-web-proxy release each runner runs: a global
default plus an optional target per runner, each a release tag pinned to its
commit. A connected runner that runs another commit is asked to update over
its control socket (`_proxy/update {ref, sha}`) right away, and an offline one
when it next connects. The machine stays in charge: it updates only when its
own `config.yaml` allows it (`updates.mode: carrier`, the default; `off`
refuses), installs only from its configured source, waits until its agents are
idle, and rolls back on its own if the new version does not connect. Progress
comes back as `update_status` (`requested`, `accepted`, `waiting`,
`installing`, `restarting`, `done`, `failed`, `refused`, `unsupported`). A
release that failed on a runner is not asked for again on reconnect; retry it
explicitly.

| | REST (`/api/v1/acp/runners`) | Management MCP |
|---|---|---|
| See versions, targets and update states | `GET /proxy-version` (also `proxy` on every runner) | `list_runner_versions` |
| Set the default (admin) | `PUT /proxy-version {"ref": "v0.5.0"}` | `set_runner_proxy_version(ref="v0.5.0")` |
| Set one runner (owner or admin) | `PUT /proxy-version {"ref", "runner_ids": [...]}` | `set_runner_proxy_version(ref=..., runner_id=...)` |
| Clear a target | `PUT /proxy-version {"ref": null, ...}` | `set_runner_proxy_version(clear=true, ...)` |
| Ask again | `POST /{runner_id}/update` | `retry_runner_update(runner_id)` |
| Turn auto-update on/off for a runner (owner or admin) | `PATCH /{runner_id} {"proxy_auto_update": false}` | `set_runner_auto_update(runner_id, enabled)` |
| Look for a new release now (admin) | `POST /proxy-release/check` | — |

`sha` is optional: without it carrier looks up the commit the tag names on
GitHub (`ACP_PROXY_REPO`, default `comtihon/acp-web-proxy`). Branches are
refused. Runners on acp-web-proxy < 0.5 report `unsupported`; run
`acp-web-proxy install` on the machine once to move it to a version that can
update itself. Details: [acp-web-proxy docs/runners.md](https://github.com/comtihon/acp-web-proxy/blob/main/docs/runners.md#updates).

#### Auto-update (new releases)

Every runner has `proxy_auto_update` (on by default; the "Enable proxy
autoupdate" checkbox of a runner agent in the UI). Carrier's release watcher
asks GitHub for the latest release of `ACP_PROXY_REPO` every
`PROXY_RELEASE_CHECK_INTERVAL_S` (one replica at a time, by a lease in Mongo;
an unchanged release costs a 304 thanks to its ETag) and takes it only when:

- its tag is a plain `vX.Y.Z`, it is neither a draft nor a pre-release, and it
  is newer than the current default;
- it was published by the release workflow (`PROXY_RELEASE_REQUIRE_BOT`);
- it is at least `PROXY_RELEASE_SOAK_S` old, so a bad release can be pulled
  first.

The tag is then pinned to its commit, made the default, and runners that follow
the default are asked to update (offline ones when they connect). Precedence:
a release set on a runner itself always wins; with auto-update off and no
release of its own, a runner is never asked to update; each release is applied
once, so an operator who moves the default back keeps it there until the next
release. The last check (`result`: `applied`, `current`, `soaking`, `skipped`,
`no_release`, `error`) is under `auto_update.last_check` in
`GET /proxy-version` and `list_runner_versions`.

## Usage limits (ACP agents)

When a subscription agent runs out of quota mid-step, carrier parks the step
instead of failing it: the run state carries `_quota_wait_<step>` (`resume_at`,
`kind`, `message`), and at the reset time carrier continues the same session
with a "continue where you stopped" prompt — over the same connection, or with
`session/load` on a new one when the old one is gone (also after a carrier
restart). Reset times come from Claude's `_claude/rateLimit` updates or its
"resets 3pm (Europe/Berlin)" message, and from Codex's "Try again at 3:42 PM"
(in the runner's time zone). No reset time: retry every `ACP_QUOTA_RETRY_S`.
Out of credits / spend cap: the step fails. A runner remembers an agent's limit,
so later steps wait before launching it. Nothing waits longer than
`ACP_QUOTA_MAX_WAIT_S`.

## Concurrency limits (agent runtimes)

An agent runtime can be limited to N runs at once **across every workflow of
every user** (private ones included) and every carrier replica. Runs over the
limit queue FIFO; they never fail because of it.

- `AgentDefinition.max_concurrency` (int ≥ 1, `null` = unlimited) — REST
  `POST/PUT /api/v1/agents` (PUT: omitted keeps the stored value, `null`
  clears), MCP `create_agent` / `update_agent` (`0` clears).
- `Runner.agent_concurrency` (`{"claude": 1}`) — per agent on a machine,
  `PATCH /api/v1/acp/runners/{id} {"agent_concurrency": {"claude": 1, "codex": null}}`
  (merged; `null`/`0` removes), MCP `update_runner_concurrency`.

The runtime key is `runner:<runner_id>:<acp_agent>` for runner agents (the
definition's `acp_agent`, else the runner's default agent) and
`agent:<agent_id>` for everything else. The effective limit is the lowest
configured value: for a runner key, the runner's cap and `max_concurrency` of
every agent definition using that runner agent. Nothing configured: no gating.

Slots are leases in MongoDB (`agent_runtime_leases`, one document per key,
single-document atomic updates). A holder heartbeats every
`AGENT_CONCURRENCY_TTL_S / 4`; a slot not refreshed for
`AGENT_CONCURRENCY_TTL_S` (default 120) is freed, so a crashed replica releases
its runs' slots. Waiters poll every `AGENT_CONCURRENCY_POLL_S` (default 2).
While a step waits, the run state carries `_queue_wait_<step>`
(`{key, limit, position, holders, since, agent_id}`, position 1-based). A step
parked on a usage limit gives up its slot and queues again before resuming; a
step re-attached after a restart takes its slot back even if that briefly
exceeds the limit. `GET /api/v1/agent-runtimes/concurrency[?key=]` (MCP
`list_agent_concurrency`) lists holders and queue per key; runs of workflows
the caller cannot see are counted but shown as `hidden`.

## Two images: `slim` and `full`

The backend ships as two images built from the same `Dockerfile`:

| tag | contains | `local` runtime |
|---|---|---|
| `ghcr.io/comtihon/ai-agents-carrier:latest` / `:vX.Y.Z` | the backend alone | unavailable |
| `ghcr.io/comtihon/ai-agents-carrier:latest-full` / `:vX.Y.Z-full` | the backend plus [pi-cloud-agent](https://github.com/comtihon/pi-cloud-agent) and a Node runtime | ready — `LOCAL_AGENT_DIR` is preset to `/opt/pi-cloud-agent` |

The unsuffixed tags stay slim, so an existing deployment keeps resolving to the
image it always did; moving to `full` is a deliberate change of tag.

`full` copies the agent out of the published `ghcr.io/comtihon/pi-cloud-agent`
image rather than rebuilding it, so the two cannot drift: one image remains the
single definition of what the agent is. Pin a different one with
`--build-arg PI_AGENT_IMAGE=ghcr.io/comtihon/pi-cloud-agent:v0.1.5`.

```bash
docker build -t carrier:slim .                  # slim is the default target
docker build -t carrier:full --target full .
```

**What `full` costs you.** The agent stops being isolated. On `docker` and `k8s`
it gets its own container, its own service account and its own filesystem; run
as `local` it is a child process of the backend, sharing the backend's pod,
filesystem, environment and service-account token. Agents run model-authored
code, so that is a real reduction in blast-radius containment — the separate
`langgraph-agent` identity exists precisely to avoid it. Use `full` where that
trade is worth not needing a registry, a chart, or cluster permissions at run
time; prefer `k8s` or `docker` otherwise.

`full` carries Node, the agent and its `git` / `ripgrep` / `jq` helpers. It does
not carry the agent image's heavier tooling (`gcloud`, `kubectl`, `gh`, `uv`,
`semble`, `graphify`), so an agent granted one of those through `AGENT_TOOLS`
needs the `docker` or `k8s` runtime.

```yaml
# Example agent definition (managed via API or copilot_ui)
id: researcher
name: Researcher
default_runtime: docker
image: europe-west4-docker.pkg.dev/myorg/registry/langgraph-agent:0.1.6
agent_input:
  system_prompt: "You are a research agent with access to bash and code-search tools."
  model: claude-opus-4-7
  max_tokens: 8096
health_timeout: 300     # seconds to wait for /health after container starts
```

**Agent HTTP protocol** — the backend calls the agent container:

```
POST /start     {run_id, input, callback_url, agent_config}  → 202 Accepted
GET  /health    → 200 when ready
POST /terminate → graceful shutdown
```

The agent calls back to the backend:

```
POST {callback_url}/api/v1/runs/{run_id}/agent/output    {output: {...}}
POST {callback_url}/api/v1/runs/{run_id}/agent/progress  {message: str}
POST {callback_url}/api/v1/runs/{run_id}/agent/question  {question, options?}
GET  {callback_url}/api/v1/runs/{run_id}/agent/input     (long-poll for answer)
```

Progress messages starting with `__token__:` carry live token counts: `__token__:{"input_tokens":N,"output_tokens":N,"total_tokens":N}` — the backend stores these in `_live_token_usage` and surfaces them in the run response for real-time display.

**Credential forwarding** — any env var in the backend matching a credential suffix (`_API_KEY`, `_TOKEN`, `_JSON`, `_SECRET`, `_CREDENTIALS`) is automatically available to forward to agent containers via the `env_vars` step config. The list is exposed at `GET /api/v1/llm/config/keys` (names only, no values).
