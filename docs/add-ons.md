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
| [`mcp`](#mcp) | MCP servers from `MCP_INTEGRATIONS` | `servers: {name: bool}` |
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

Two names are reserved and never granted by this add-on: `datasources`
(use [`datasource`](#datasource) add-ons) and `brain` (use `brain_access`,
see [gbrain](gbrain.md)). Details: [MCP integrations](mcp-integrations.md).

### tools

Turns on bash-level tools declared by the operator in `AGENT_TOOLS`. Each tool
has a `command` (the binary the agent needs on PATH), an `env` (how each
variable is filled: a literal `value`, `from_config` a backend key, or
`github_app: true` for a GitHub App installation token), and optionally
`cli_tools` (CLI invocations exposed as MCP-style tool calls), `bash_match`
and a `workspace_hook`. `GET /api/v1/agents/tools` lists them with whether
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

### LangSmith tracing

Set `LANGCHAIN_TRACING_V2=true` and `LANGCHAIN_API_KEY` to send all LLM calls
to LangSmith. The LangSmith run URL is included in the run trace response
(`GET /runs/{id}/trace`).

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
