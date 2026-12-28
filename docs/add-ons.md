# Add-ons

"Add-on" means two different things in carrier:

- **[Agent add-ons](#agent-add-ons)** are attached to an agent definition and
  decide what the agent may reach at run time: MCP servers, bash tools, data
  source operations, a persistent workspace.
- **[Deployment add-ons](#deployment-add-ons)** are optional integrations of
  the whole deployment, turned on by environment variables: Slack approvals,
  LangSmith tracing, OpenHands, custom LLM providers.

## Agent add-ons

An agent's `addons` is a list of objects, each with a `type`. Every add-on is
default-deny: no add-on of a type means nothing of that type is granted.

| `type` | Grants | Fields |
|---|---|---|
| [`mcp`](#mcp) | MCP servers from `MCP_INTEGRATIONS` | `servers: {name: bool \| access level}` |
| [`tools`](#tools) | bash-level tools from `AGENT_TOOLS` | `tools: {name: bool}` |
| [`datasource`](#datasource) | operations of one registered data source | `source_id`, `allowed_operations: [..]` |
| [`s3`](#s3) | a workspace kept between steps and runs | `bucket`, `path` |

Every add-on also has `hidden` (bool, default `false`); the backend stores it
but does not act on it.

Add-ons are set with the agent (`POST/PUT /api/v1/agents`, `addons` field),
or alone with `GET/PUT /api/v1/agents/{id}/addons {"addons": [...]}`. A
workflow step (or a dynamic step's `agent_pool` entry) may override them for
one use: a step add-on replaces the agent's add-on of the same type, and
`datasource` add-ons are merged by `source_id`. See
[Agents → Per-step runtime and add-ons](agents.md#runtimes).

Add-ons are resolved when a step starts. Editing them does not change what a
running agent may do. The dynamic-workflow dispatcher also reads them: its
agent roster lists each agent's MCP servers, tools, data sources and whether
it has a persistent workspace.

```yaml
addons:
  - type: mcp
    servers: {github: true, sentry: true, jira: false}
  - type: tools
    tools: {github: true, graphify: true}
  - type: datasource
    source_id: crm
    allowed_operations: [search_contacts, get_contact]
  - type: s3
    bucket: my-agent-workspaces
    path: "runs/{workflow_id}"
```

### mcp

Turns on MCP servers declared by the operator in `MCP_INTEGRATIONS`
(`mcpIntegrations` in Helm). Only servers set to `true` are granted; a name
that is not declared is ignored with a warning.
`GET /api/v1/agents/mcp-integrations` lists the declared servers.

At run time each granted server becomes an entry in `agent_config.mcp_servers`:
a stdio server as its command and env, an HTTP/SSE server as its URL and its
resolved bearer. With the credential broker on (`MCP_BROKER_ENABLED`), a
server that carries a credential is reached through carrier's
`/mcp/proxy/<name>` with a per-step grant instead, and the agent never sees
the token. On [runners](acp-agents.md#add-ons-on-a-runner), servers that
need a carrier credential are withheld unless brokered.

#### Access levels

Instead of `true`, a server can be given an **access level** that narrows it
for this agent. It can only take away from the operator's ceiling (the
server's `allowed_tools` in `MCP_INTEGRATIONS`), never add to it:

```yaml
addons:
  - type: mcp
    servers:
      github:                      # a QA agent: read-only GitHub
        preset: read_only          # UI hint only; the fields below decide
        tools: ["get_*", "list_*", "search_*", "*_read"]
        permissions: {contents: read, pull_requests: read, issues: read,
                      checks: read, statuses: read, actions: read, metadata: read}
        git_read: true
      sentry: true                 # full ceiling, as before
```

| Field | Default | Meaning |
|---|---|---|
| `enabled` | `true` | `false` turns the server off (like `false`). |
| `preset` | `custom` | `full`, `read_write`, `read_only`, `issues` or `custom`. Only remembered for the UI. |
| `tools` | `null` | fnmatch globs; a tool must match one of them **and** the ceiling. `null` = no extra limit. |
| `permissions` | `null` | GitHub App permissions (`contents`, `issues`, `pull_requests`, `checks`, `statuses`, `actions`, `metadata`, `workflows`, …) → `read` or `write`. The installation token carrier mints for this agent carries exactly these, so GitHub itself refuses anything else. `null` = everything the App has except `workflows`: writing workflow files means running code with the repository's secrets, so that has to be named here. `auth: github_app` servers only. |
| `git_read` | `true` | Read-only git clone credentials (if the server has `git_read` and the step lists `github_repositories`). Also needs `contents` to be readable under `permissions`. |

`true` and `{preset: full}` grant exactly what `true` always did. An empty
`permissions: {}` or `tools: []` leaves nothing to grant: the server is not
handed to the agent at all. An unknown level (anything but `read`/`write`)
is rejected when the agent is saved (HTTP 422).

Access levels are enforced by the credential broker (`MCP_BROKER_ENABLED`):
the tool lists travel in the agent's grant and are checked on both
`tools/list` and `tools/call`, the permissions go into the minted token.
A server that is not brokered cannot be narrowed; if a level narrows one
anyway, the server is withheld (logged).

For `auth: github_app` servers the broker also refuses what
[no agent may do](github.md#agents-never), whatever the level: writing to the default or a
protected branch, merging, and changing carrier's own labels.

**Workflows narrow further.** A static agent step, a `dynamic` step and an
`agent_pool` entry take `mcp_access: {<server>: <level> | null}` with the same
fields (no `enabled`). Each layer can only restrict: the effective access is
the intersection of the operator's ceiling, the agent's level, the step's and
the pool entry's —

- a tool is allowed only if it matches a glob in every layer that lists tools;
- a permission survives only if every layer that lists permissions has it, at
  the lowest level any of them gives;
- `git_read` needs every layer to allow it;
- `null` for a server denies it for that use. A server the agent does not have
  is a no-op (logged).

```yaml
steps:
  - id: review
    type: langgraph-agent
    agent_id: coder                 # read/write on its own
    github_repositories: [acme/api]
    mcp_access:
      github: {preset: read_only, tools: ["get_*", "list_*", "search_*"],
               permissions: {contents: read, pull_requests: read, metadata: read}}
      sentry: null                  # not in this step
```

`GET /api/v1/integrations/mcp/access-presets` lists every MCP server with its
ceiling and the presets (see [GitHub → Agent access levels](github.md#agent-access-levels)).

Two names are reserved and never granted by this add-on: `datasources`
(use [`datasource`](#datasource) add-ons) and `brain` (use `brain_access`,
see [gbrain](gbrain.md)). Details: [MCP integrations](mcp-integrations.md).

### tools

Turns on bash-level tools declared by the operator in `AGENT_TOOLS`. Each tool
has a `command` (the binary the agent needs on PATH), an `env` (how each
variable is filled: a literal `value`, `from_config` a backend key, or
`github_app: true` for a GitHub App installation token), and optionally
`cli_tools` (CLI invocations exposed as MCP-style tool calls), `bash_match`
and a `workspace_hook`. A `github_app: true` token is the agent's own to use, without
[carrier's checks](github.md#agents-never): give it only the `permissions` it needs. `GET /api/v1/agents/tools` lists them with whether
their env resolves (`configured`).

At run time:

- each granted tool goes to the agent in `agent_config.tools` with its
  resolved env; the agent registers it only if its command is on PATH;
- the commands of tools the agent was **not** granted go into
  `blocked_commands`, which the runtime shadows with an exit-127 stub (and ACP
  steps refuse in permission requests) — unless a granted tool or stdio MCP
  server uses the same command;
- every env var any tool claims is removed from the agent's general
  credentials, so a tool's secret reaches only agents granted that tool.

On a runner the tool list is sent without its env: tool secrets never go to a
user's machine.

### datasource

Grants operations of one registered [data source](data-sources.md). The agent
never gets the data source's credential: it calls carrier's
`/mcp/datasources` with a signed grant listing exactly the allowed
operations, and carrier calls the upstream API itself.

- `allowed_operations` is the authorization. An **empty list grants nothing**
  — it is never a wildcard. Ticking a write operation authorizes writes; there
  is no separate flag.
- An agent may have several `datasource` add-ons; the grant is the union.
- A dynamic step can hand a job more sources (`datasources` on the step), on
  top of the agent's own.
- Requires the in-process bridge (`MCP_DATASOURCES_ENABLED`). Its grant lives
  `DATASOURCE_GRANT_TTL_SECONDS`.

An `mcp` add-on that still turns on `datasources` grants nothing and logs a
warning.

### s3

A workspace kept in object storage: `gs://<bucket>/<path>/workspace.tar.gz`
(Google Cloud Storage, despite the name). `path` may contain `{workflow_id}`
(filled with the **run** id) and `{project_id}` (from the run state).

- Pod agents (pi-cloud-agent) get `s3_bucket` and `s3_path` in
  `agent_config.extra`, restore the workspace before they start and upload it
  afterwards, with the pod's own bucket access.
- Runner agents get signed GET/PUT URLs instead and need no bucket access; see
  [ACP agents](acp-agents.md#add-ons-on-a-runner). `agent_input.workspace_exclude`
  keeps files out of the upload.
- Pod and runner steps of one run with the same path share one workspace, and
  a pool run that moves to another machine continues from it.

Browse a run's workspace: `GET /api/v1/agents/{id}/s3/files?run_id=…` and
`GET /api/v1/agents/{id}/s3/download?run_id=…&file_path=…` (a short-lived
signed URL; the path must be inside the add-on's prefix).

## Deployment add-ons

### Slack approvals

Set `SLACK_BOT_TOKEN`, `SLACK_SIGNING_SECRET` and `SLACK_APPROVALS_CHANNEL` to
send approval requests to a Slack channel. The `human_approval` step's
`notify` block targets Slack via webhook or the bot token. Agent questions
also go to that channel when it is configured.

**Always set `SLACK_SIGNING_SECRET`.** It is how carrier knows that a button click
(`/api/v1/callbacks/slack/interactive`) or a thread reply
(`/api/v1/callbacks/slack/events`) comes from Slack. These paths take no other
credential. Without the secret:

- With `SLACK_BOT_TOKEN` set, requests are accepted unchecked: anyone who can
  reach these paths can approve, reject and answer in the name of any Slack user.
  Carrier logs an error at every start.
- Without `SLACK_BOT_TOKEN`, only the Approve and Reject buttons of a run work,
  as sent by a `notify` block to a Slack webhook. They do what `{approve_url}` and
  `{reject_url}` do. Everything else is refused with 403.

`{approve_url}` and `{reject_url}` need no login: whoever has the link, or knows
the id of the run, can decide. Send them only to people who may.

### OpenHands code execution

Set `OPENHANDS_BASE_URL` and `OPENHANDS_API_KEY`, and `OPENHANDS_MOCK_MODE=false`
(it is `true` by default), to enable the `execute` step type, which delegates
coding tasks to an OpenHands instance.

### Custom LLM providers

`LLM_INTEGRATIONS` accepts a JSON array of OpenAI- or Anthropic-compatible
endpoints:

```bash
LLM_INTEGRATIONS='[{"name":"ollama","base_url":"http://localhost:11434/v1","default_model":"llama3","api_key_env":"OLLAMA_API_KEY"}]'
LLM_PROVIDER=ollama
```

| Field | Meaning |
|---|---|
| `name` | Referenced as `llm_provider` in workflow steps and in an agent's `agent_input`. |
| `base_url`, `default_model` | The endpoint and its default model. |
| `api_key_env` | Env var holding the key. Default `<NAME>_API_KEY`. |
| `allowed_models` | Models an agent may request through carrier's LLM proxy (credential broker), as globs. Default `["*"]`. |
| `api_style` | `auto` (default; Anthropic when the URL is on anthropic.com), `anthropic` or `openai`. Used by the LLM proxy. |

`LLM_PROVIDER` is the default when a step or agent names none. Every
configured provider's key is passed to agent steps (or, with the broker, a
grant for carrier's LLM proxy).
