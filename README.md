# AI Agents Carrier

Workflow orchestration backend for AI-assisted software delivery. Workflows are defined in YAML, run as LangGraph graphs, and can involve LLM reasoning, MCP tool calls, human approval gates, cron/webhook triggers, and autonomous code execution via OpenHands.

---

## How to run

```bash
docker-compose up -d          # start MongoDB
pip install -e ".[dev]"       # install deps
cp .env.example .env          # configure (see below)
uvicorn app.main:app --reload
```

API at `http://localhost:8000`. Health check: `GET /health`.

---

## Configuration

| Variable | Default | Description |
|---|---|---|
| `LLM_PROVIDER` | — | `anthropic` or `openai` |
| `LLM_MODEL` | provider default | Model name override |
| `ANTHROPIC_API_KEY` | — | Required when `LLM_PROVIDER=anthropic` |
| `OPENAI_API_KEY` | — | Required when `LLM_PROVIDER=openai` |
| `GOOGLE_API_KEY` | — | Required when `LLM_PROVIDER=google` |
| `MONGODB_URI` | `mongodb://localhost:27017` | MongoDB connection string |
| `MONGODB_DATABASE` | `langgraph_backend` | Database name |
| `WORKFLOW_BACKEND` | `localfiles` | `localfiles` or `mongodb` |
| `GRAPH_DEFINITIONS_PATH` | `graphs` | Directory of YAML workflow files (localfiles backend) |
| `BASE_URL` | `http://localhost:8000` | Public URL — used to build approval callback links |
| `WEBHOOK_SECRET` | — | HMAC-SHA256 secret for incoming webhook signatures |
| `PUBSUB_ENABLED` | `false` | Subscribe to the topics of `pubsub` trigger steps |
| `PUBSUB_PROJECT_ID` | — | GCP project short topic / subscription names resolve against |
| `PUBSUB_SUBSCRIPTION_PREFIX` | `aac-` | Prefix for subscriptions the backend creates itself |
| `PUBSUB_ACK_DEADLINE_SECONDS` | `60` | Ack deadline for created subscriptions |
| `PUBSUB_MAX_MESSAGES` | `10` | Messages pulled concurrently per subscription |
| `PUBSUB_DROP_INVALID_MESSAGES` | `true` | Ack (drop) events failing schema validation instead of nacking them |
| `PUBSUB_DELETE_ORPHANED_SUBSCRIPTIONS` | `true` | Delete a backend-created subscription once its last trigger step is gone |
| `PUBSUB_PUBLISH_ALLOWED_TOPICS` | — | Comma-separated `fnmatch` globs of topics `pubsub_publish` steps may publish to, matched against the full path and the short name. Empty disables publishing |
| `OAUTH_ENABLED` | `false` | Enable JWT Bearer auth on all endpoints |
| `OAUTH_JWKS_URL` | — | JWKS endpoint for token validation |
| `OAUTH_ISSUER` | — | Expected token issuer; also where the userinfo endpoint is derived from |
| `OAUTH_AUDIENCE` | — | Expected audience, or several comma-separated (a token passes with any one); audience is not verified when unset |
| `OAUTH_USERINFO_URL` | `<OAUTH_ISSUER>/oidc/v1/userinfo` | The identity provider's userinfo endpoint (opaque tokens; `OAUTH_USERINFO_CLAIMS`). Pocket ID: `<issuer>/api/oidc/userinfo` |
| `OAUTH_USERINFO_CLAIMS` | `false` | Add the userinfo claims a validated JWT lacks (groups, email, name) for providers whose access tokens carry none (Pocket ID). Never replaces a token claim; cached per token for 5 minutes; a failed call leaves the token's own claims |
| `AUTH_ENFORCE_PERMISSIONS` | `false` | Enforce the role→permission model. Off = every authenticated caller has full access, and denials are only reported (see [Role-based permissions](#role-based-permissions)) |
| `AUTH_PROJECT_ID` | — | Identity-provider project whose roles claim is read (machine tokens carry `urn:zitadel:iam:org:project:<id>:roles`) |
| `AUTH_ACCESS_ROLES` | `[]` | Roles allowed to reach the API at all. Allow-list: an unlisted role is denied |
| `AUTH_READ_ROLES` | `[]` | Roles granted READ (`GET`/`HEAD`/`OPTIONS`, and the `list_*` / `get_*` tools) |
| `AUTH_WRITE_ROLES` | `[]` | Roles granted WRITE (`POST`/`PUT`/`PATCH`, creates, updates, run control) |
| `AUTH_DELETE_ROLES` | `[]` | Roles granted DELETE (`DELETE`, and the `delete_*` tools) |
| `AUTH_ADMIN_ROLES` | `[]` | Roles granted ADMIN — `python` steps with `sandbox: false`, which run inside the backend process. Keep this narrowest |
| `AUTH_SUPER_ADMIN_ROLES` | `[]` → `AUTH_ADMIN_ROLES` | Roles granted SUPER_ADMIN — system-wide visibility (every private and team resource, every run) and team management. Empty falls back to `AUTH_ADMIN_ROLES`; set it when ADMIN is a broad operations role |
| `AUTH_DENY_ROLES` | `["CLIENT", "CLIENT_ADMIN", "CLIENT_PROJECT_MANAGER", "CLIENT_VIEWER", "ORG_USER_MANAGER"]` | Roles that deny everything, even alongside an allowed role — the customer roles of an identity provider shared with staff. Checked before the lists above, and against the token's roles even when a login script replaces them. `[]` disables it |
| `AUTH_LOGIN_SCRIPT` | — | JavaScript run when a user logs in, to derive their roles, profile and team from the token (see [Login script](#login-script)) |
| `AUTH_LOGIN_SCRIPT_PATH` | — | Path to a file holding the login script, e.g. a mounted ConfigMap. Set this or `AUTH_LOGIN_SCRIPT`, not both: startup fails if both are set |
| `AUTH_LOGIN_SCRIPT_TIMEOUT_MS` | `1000` | Wall-clock budget for one run of the login script |
| `MANAGEMENT_MCP_API_KEY` | — | Static key for `/mcp/management`. Capped below ADMIN: a shared secret cannot be attributed to a person, so it can never create or change a data source (`base_url`, credentials) or submit an `http_call` step — both need ADMIN, i.e. a user token |
| `MCP_DATASOURCES_API_KEY_LOOPBACK_ONLY` | `true` | Accept the unscoped static `MCP_DATASOURCES_API_KEY` only from loopback (the backend's own MCP client). Agents use per-run grants and are unaffected; an off-pod caller presenting the static key gets 401. Set `false` only if `MCP_DATASOURCES_URL` points the backend at itself by a non-loopback address |
| `OPENHANDS_BASE_URL` | `http://openhands:3000` | OpenHands service URL |
| `OPENHANDS_API_KEY` | — | OpenHands auth token |
| `OPENHANDS_MOCK_MODE` | `true` | Return stub results instead of calling OpenHands |
| `STEP_OUTPUT_OFFLOAD` | `true` | Write every step output to the stream store as `runs/<run_id>/<step_id>[-<n>].md` and keep only references in state, the checkpoint and the run document (see [Step outputs](#step-outputs-in-object-storage)) |
| `STEP_OUTPUT_INLINE_MAX_BYTES` | `256` | Outputs whose JSON is at most this size also stay inline (they are no bigger than their reference) |
| `STEP_INPUT_HYDRATE_MAX_BYTES` | `33554432` | Cap on stored outputs resolved into memory for one step before it runs |
| `STEP_OUTPUT_DISPLAY_MAX_BYTES` | `2097152` | Stored outputs a run API response resolves inline for display; the rest stay references with a `download_url` |
| `STATE_DIVERGENCE_PROBE` | `false` | Log every key where the runner's hand-merged run state disagrees with the LangGraph checkpoint. Diagnostic only — never writes — and costs one extra checkpoint read per node |
| `DOCKER_REGISTRY_USERNAME` | — | Registry username for pulling private images (DockerRuntime) |
| `DOCKER_REGISTRY_PASSWORD` | — | Registry password / token for pulling private images |
| `LOCAL_AGENT_DIR` | — (`/opt/pi-cloud-agent` in the `-full` image) | Path to a [pi-cloud-agent](https://github.com/comtihon/pi-cloud-agent) checkout. Required for the `local` agent runtime |
| `LOCAL_AGENT_COMMAND` | `node src/server.js` | Command that starts the local agent's HTTP server, run with `LOCAL_AGENT_DIR` as cwd |
| `META_LLM_PROVIDER` | — | LLM provider for post-agent analysis (`anthropic` or `openai`; defaults to `LLM_PROVIDER`) |
| `META_LLM_MODEL` | `claude-haiku-4-5-20251001` | Model for post-agent meta-analysis (haiku recommended for cost/speed) |
| `ACP_RUNNERS_ENABLED` | `true` | Accept [runners](#runners-agents-on-users-machines): machines connected with acp-web-proxy |
| `ACP_PROXY_REPO` | `comtihon/acp-web-proxy` | GitHub repository where a [runner version](#runner-versions-acp-web-proxy-updates) tag is looked up when it is set without a commit |
| `PROXY_AUTO_UPDATE_ENABLED` | `true` | Run the [release watcher](#auto-update-new-releases): new acp-web-proxy releases become the runners' default. `false`: the default moves only when an operator sets it |
| `PROXY_RELEASE_CHECK_INTERVAL_S` | `3600` | How often carrier asks GitHub for the latest acp-web-proxy release (min 60) |
| `PROXY_RELEASE_SOAK_S` | `3600` | How old a release must be before carrier takes it |
| `PROXY_RELEASE_REQUIRE_BOT` | `true` | Take only releases published by `PROXY_RELEASE_BOT_LOGINS` (the release workflow) |
| `PROXY_RELEASE_BOT_LOGINS` | `["github-actions[bot]"]` | GitHub logins whose releases count |
| `ACP_RUNNER_ENROLLMENT_TTL_S` | `600` | How long a machine's approval number stays valid |
| `ACP_RUNNER_ENROLL_ROLES` | `[]` | Roles allowed to approve machines (on top of WRITE); empty = anyone with WRITE. Super admins always may |
| `ACP_RUNNER_WAIT_S` | `600` | How long a step waits for an offline runner (`agent_input.runner_wait_s` per agent) |
| `ACP_RUNNER_WORKSPACE_URL_TTL_S` | `86400` | Validity of the signed URLs a runner syncs an `s3`-addon workspace with (max 7 days; re-signed on every launch) |
| `UI_BASE_URL` | — | carrier-bridge URL; runners print `<UI_BASE_URL>/#approve-runner` as the approval link |
| `ACP_QUOTA_MAX_WAIT_S` | `86400` | Longest a step stays parked on an agent's usage limit (`agent_input.quota_max_wait_s` per agent) |
| `ACP_QUOTA_RETRY_S` | `1800` | Retry interval when an agent's limit gives no reset time |

### Role-based permissions

Authentication answers *who is calling*; this answers *what they may do*. Five
coarse tiers, and the mapping from identity-provider role names onto them is
entirely configuration, so no deployment's role names live in this repository:

| tier | grants |
|---|---|
| ACCESS | may reach the API at all — the tenancy gate |
| READ | read workflows, runs, definitions, data sources, traces |
| WRITE | create, edit and run workflows; control runs |
| DELETE | delete workflows, runs, agents, data sources |
| ADMIN | `python` steps with `sandbox: false`, which execute inside the backend process (see [`python`](#python--python-script)). Sandboxed steps, `local` included, need only WRITE |

ADMIN is not "WRITE plus a bit": its blast radius is the backend process and
every credential it holds, not the data.

**How a requirement is derived.** REST routes take theirs from the HTTP method
(`GET`→READ, `POST`/`PUT`/`PATCH`→WRITE, `DELETE`→DELETE, anything unknown→WRITE),
so a newly added route inherits a sane requirement instead of defaulting to
unprotected. The tool surfaces — `/mcp/management` and the chat agent, which both
arrive as one `POST` — cannot use the method, so their shared implementations in
`app/application/management_tools.py` and `app/application/run_control.py` are
each gated individually. The mapping is asserted in
`tests/unit/test_tool_permission_gates.py`, so a new tool fails the suite until
it is classified.

**Principals that are not users.** The `/mcp/management` static API key is a
shared secret with no person behind it: it gets READ/WRITE/DELETE and never
ADMIN. Callers that authenticate by another mechanism and carry no roles at all —
Slack HMAC callbacks, signed webhooks, Pub/Sub triggers, agent-container
callbacks — bypass this model entirely (see `_UNPROTECTED_PREFIXES` in
`app/api/middleware/auth.py`); nothing about enforcement changes them.

**Shadow mode.** With `AUTH_ENFORCE_PERMISSIONS=false` the model is still
evaluated on every authenticated request and every would-be denial is logged
while the request is served, so turning enforcement on is an evidence-based
decision. Read the evidence before flipping it:

```bash
# Every caller that would be locked out, over the last week
gcloud logging read \
  'resource.type="k8s_container"
   AND resource.labels.namespace_name="langgraph"
   AND textPayload:"RBAC shadow"' \
  --project <gcp-project> --freshness=7d --format='value(textPayload)' | sort | uniq -c | sort -rn
```

Each line names the subject id, the permission it would have been denied, the
roles it actually holds, and the method and path. An empty result over a full
business cycle is the go signal; a subject with `roles=[]` is the expected
failure and means its token carries no roles claim — the identity provider needs
to assert roles for that client (and the client to request the roles scope)
*before* enforcement goes on, not after.

Recommended order: deploy with enforcement off → read the query above → fix any
roleless client → enforce in a non-production environment → enforce in
production.

### MCP integrations

MCP servers are declared in configuration, not in code — the same contract
`AGENT_TOOLS` has for bash-level tools. Adding a server is a `values.yaml` entry;
nothing in the backend or the agent image knows any server name.

**Grant chain.** A server travels from the chart to a running agent in four steps:

1. **Declare** it in `mcpIntegrations` (helm) → rendered into `MCP_INTEGRATIONS`
   (a JSON array in the ConfigMap) plus one `secretKeyRef` env var per token.
2. **Offer** it: `GET /api/v1/agents/mcp-integrations` lists every declared
   server with `enabled` and `configured`, which is what the UI's mcp addon
   renders. A declared server with an unresolved token shows as
   `configured: false` rather than disappearing.
3. **Check** it in an agent's `mcp` addon. This is the only thing that grants a
   server: no addon means no servers, and a name the registry does not declare
   grants nothing.
4. **Spawn**: `POST /start` carries `agent_config.mcp_servers` — the checked
   servers only, each with its endpoint or argv and its *resolved* credentials.
   The agent writes them to `mcp.json` and connects; nothing is special-cased on
   its side either.

Bash-level tools follow the same path through `AGENT_TOOLS` and the `tools`
addon, with one extra step: the agent registers a granted tool only if its
`command` is actually on PATH, and the runtime shadows every command it was not
granted with an exit-127 stub.

```yaml
mcpIntegrations:
  - name: github
    transport: streamable_http
    url: https://api.githubcopilot.com/mcp/
    apiKeySecret:                      # → GITHUB_MCP_API_KEY from this Secret
      name: langgraph-backend-secrets
      key: GITHUB_MCP_TOKEN
  - name: jira                         # stdio: sooperset/mcp-atlassian via uvx
    transport: stdio
    command: uvx
    args: ["mcp-atlassian"]
    envFromConfig:                     # copies backend env vars into its env
      JIRA_URL: MCP_JIRA_JIRA_URL
      JIRA_USERNAME: MCP_JIRA_USERNAME
      JIRA_API_TOKEN: MCP_JIRA_API_TOKEN
  - name: semble
    transport: stdio
    command: semble
    prestartHttp: false                # CLI has no --transport/--port flags
    eagerStart: false                  # agent-side binary, not in this container
```

| Field | Meaning |
|---|---|
| `name` | Server name, as shown in the mcp addon picker |
| `enabled` | `false` hides it from agents without deleting the entry (default `true`) |
| `transport` | `streamable_http` \| `sse` \| `stdio` |
| `url` | Endpoint (HTTP transports) |
| `agentUrl` | Endpoint a spawned agent must dial, when `url` is not resolvable from an agent pod |
| `apiKeyEnv` / `apiKeySecret` | Env var carrying the bearer token, and the Secret filling it. Defaults to `<NAME>_MCP_API_KEY` |
| `command` / `args` | Binary and argv (stdio transport) |
| `env` / `envFromConfig` | Literal env vars, or ones copied from a backend env var / `.env` key |
| `prestartHttp` | `false` when the CLI cannot be re-hosted over HTTP by the agent |
| `eagerStart` | `false` when the backend must not dial the server during startup |

Tokens are referenced by env var name, never inlined: the JSON blob lives in a
ConfigMap, so `apiKeyEnv` + `apiKeySecret` keeps the secret in a Secret. For a
local `.env`, `MCP_INTEGRATIONS` accepts an inline `api_key` instead.

**How a server authenticates.** Four mechanisms, and which one applies is a
property of the vendor, not a choice:

| Mechanism | Declare it as | Works from a backend? |
|---|---|---|
| Static bearer token (PAT, app token, copilot token) | HTTP entry, `apiKeyEnv` + `apiKeySecret` | Yes — this is the normal case |
| Static token read by a self-hosted server | stdio entry, `envFromConfig` | Yes |
| No credential (localhost dev servers) | HTTP entry, `auth: none` | Yes |
| User-delegated OAuth 2.1 (auth code + PKCE, often with dynamic client registration) | — | **No** |

The last row is the one that bites. A vendor whose only MCP auth is delegated
OAuth needs a human to complete a browser consent flow, so no deployment-time
configuration reaches it — `mcp.hubspot.com`, `mcp.notion.com`,
`mcp.miro.com` and Figma's hosted endpoint are all in this category today. This
is not something `SERVICE_AUTH_*` can paper over: that facility implements the
OAuth2 **JWT bearer** grant (RFC 7523), a client-to-authorization-server flow,
and these vendors do not offer a client-credentials or JWT-bearer grant for MCP
at all. Two ways around it:

- **Self-host a server that takes a static token.** Notion's official
  `@notionhq/notion-mcp-server` reads an internal-integration token from
  `NOTION_TOKEN`, so it becomes an ordinary stdio entry with `envFromConfig`.
- **Skip MCP and use a data source.** The vendor's REST API almost always
  accepts a static token even when its MCP server does not. This is the right
  answer for HubSpot: its remote MCP server is OAuth-2.1-only, while its REST API
  takes a private-app token — so it goes in as a data source and reaches agents
  through the `datasources` bridge. (`@hubspot/mcp-server` on npm is tooling for
  building HubSpot apps, not a CRM-data server, so it is not a substitute.)

Because a tokenless HTTP entry is far more often an unfinished one than a
genuinely open endpoint, `auth` defaults to `bearer`: an entry with no token
resolving is reported `configured: false` in the picker instead of looking ready
and failing at first use. State `auth: none` to opt out.

**MCP entry or bash tool?** Both registries end at the same agent, so pick by
what the thing actually is:

| The binary… | Goes in | Why |
|---|---|---|
| serves MCP over stdio or HTTP (`semble`, `uvx mcp-atlassian`) | `mcpIntegrations` | The server publishes its own tool schemas and instructions; hand-writing them as `cli_tools` would duplicate what it already declares |
| is only a CLI (`graphify`, `kubectl`, `gcloud`) | `AGENT_TOOLS` | Nothing to introspect, so the invocations are declared as `cli_tools` — and the agent gets a PATH check plus exit-127 stubbing of the binary for agents without the grant |

`semble` is an MCP server (`semble[mcp]`, bare `semble` speaks stdio JSON-RPC) that
happens to live in the agent image rather than behind a URL, which is exactly what
`eagerStart: false` + `prestartHttp: false` express. `graphify` has no MCP mode, so
it is a tool. A binary that is both is declared once, on whichever side you want
the agent to use.

One consequence worth knowing: an ungranted MCP server's launcher is *not*
stubbed on PATH the way an ungranted tool's command is, so an agent can still
invoke that binary from bash. Conversely, a command a granted stdio server needs
is never stubbed on behalf of some other ungranted entry — one entry's denial does
not revoke another's grant.

**Migrating from the per-server env vars.** `MCP_<NAME>_ENABLED` / `_URL` /
`_API_KEY` are no longer read. Port each one to an `mcpIntegrations` entry —
`MCP_FOO_URL` becomes `url`, `MCP_FOO_API_KEY` becomes an `apiKeySecret`, and
Jira's stdio vars become `envFromConfig` as shown above. Stale vars are ignored
rather than rejected, so startup logs every `MCP_<NAME>_ENABLED=true` that has no
matching entry: check the log after upgrading, because an unported server simply
stops being offered.

**Data sources are not MCP entries.** The in-process `datasources` server is
always available and needs no declaration — every data source configured through
`/api/v1/datasources` becomes an MCP tool (`ds_<source>_<operation>`) on it, and
the backend executes those calls itself with the source's stored credentials. So
an API that only offers REST (or one whose MCP server needs an OAuth flow this
registry cannot drive) is added as a data source, and agents reach it by
checking `datasources` in their mcp addon. The backend dials the mount over
loopback while agents are handed `AGENT_CALLBACK_URL` (or `BASE_URL`) +
`/mcp/datasources` — set `MCP_DATASOURCES_API_KEY` so they are let in. Disable
the bridge with `MCP_DATASOURCES_ENABLED=false`, or declare an entry named
`datasources` to override its addressing.

**HTTP request size.** Carrier's MCP endpoints accept request bodies up to 4 MiB.

**Audit log.** Every tool call on `/mcp/management` and `/mcp/datasources` logs one
line on the `app.audit.mcp` logger: `mcp_audit {"server", "tool", "caller", "outcome",
"duration_ms", "arg_keys", ...}`. `caller` is `user` (with `user_id`, `email`), `grant`
(with `run_id`, `agent_id`) or `static_key`; `outcome` is `ok`, `refused` or `error`.
Argument values are never logged, only their names.

### Docker runtime — private registry auth

When a workflow step uses `runtime: docker`, the backend pulls the agent image via the Docker daemon. For private registries, set credentials via env vars:

| Registry | `DOCKER_REGISTRY_USERNAME` | `DOCKER_REGISTRY_PASSWORD` |
|---|---|---|
| Google Artifact Registry | `oauth2accesstoken` | `$(gcloud auth print-access-token)` |
| AWS ECR | `AWS` | `$(aws ecr get-login-password --region <region>)` |
| Docker Hub / other | your username | password or personal access token |

No credentials set → pull proceeds without auth (public images, or if the Docker daemon already has credentials configured via `docker login`).

**Local `.env`:**
```bash
DOCKER_REGISTRY_USERNAME=oauth2accesstoken
DOCKER_REGISTRY_PASSWORD=ya29.your-token-here
```

**Kubernetes secret:**
```yaml
apiVersion: v1
kind: Secret
metadata:
  name: registry-credentials
stringData:
  DOCKER_REGISTRY_USERNAME: oauth2accesstoken
  DOCKER_REGISTRY_PASSWORD: <token>
```
Then reference with `envFrom: - secretRef: name: registry-credentials` in the deployment.

### Agent meta-analysis

After each `langgraph-agent` or `claude-agent` step completes, the backend runs a lightweight internal LLM call to decide how to proceed:

- **PROCEED** — agent answered the request; workflow continues normally
- **ASK_CLARIFICATION** — agent was blocked or needs more info; the UI shows a question form before the workflow continues
- **ASK_APPROVAL** — output should be reviewed by a human (falls through to the next `human_approval` step)

Configure with a fast, cheap model to minimise cost:

```env
META_LLM_PROVIDER=anthropic
META_LLM_MODEL=claude-haiku-4-5-20251001
```

When `META_LLM_PROVIDER` is not set, the main `LLM_PROVIDER` value is used.

---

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

---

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
  output_mapping:                # map individual agent output keys → state keys (optional)
    result: agent_result
  ignore_errors: true            # optional — on failure store {error, ok: false} under
                                 #   output_key (default: the step id) and continue
```

**Failures.** By default a failed agent step fails the run: every later step is
skipped. With `ignore_errors: true` the failure — the agent could not be spawned,
the runner stayed offline, the ACP turn errored or ran out of quota, the
concurrency queue could not be joined, the output missed `output_mapping`, the
meta-LLM rejected it — lands as `{"error": "...", "ok": false}` under
`output_key` (the step id when unset) and the next step runs, so a later step can
route on it or report it. Cancelling or terminating the run still stops it.
There is no per-step wall-clock limit for agent steps; bound long work inside
the agent's own task.

**After the agent completes**, a meta-LLM call analyzes the output and decides:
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

### `cron` — scheduled trigger

Entry-point step. Registers a cron job; each firing creates a new run.

```yaml
- id: trigger
  type: cron
  schedule: "0 9 * * 1-5"             # 5-field UTC cron
  request_template: "Daily run on {date}"
```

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

Instead of repeating topic and schema, a step can point at a pre-configured [event](#events); step fields override whatever the event sets:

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

---

## Agents

Agents are registered persistent definitions that `langgraph-agent` / `claude-agent` steps look up by `agent_id`. Each definition stores the runtime type, Docker image, and the `agent_input` dict (system prompt, model, tools, etc.) forwarded to the agent on every run.

**Runtimes.** All three run the same agent — [pi-cloud-agent](https://github.com/comtihon/pi-cloud-agent), the pi coding agent behind an HTTP server — so a workflow behaves the same on a laptop as in a cluster. Only the packaging differs:

| runtime  | how the agent is started | configured by |
|----------|--------------------------|---------------|
| `local`  | child process of the backend on a free localhost port | `LOCAL_AGENT_DIR` (a pi-cloud-agent checkout), `LOCAL_AGENT_COMMAND` |
| `docker` | container, random host port | `image` on the definition, `DOCKER_REGISTRY_*` for private registries |
| `k8s`    | Helm release in `AGENT_NAMESPACE` | `helm_chart` / `helm_values`, `AGENT_SERVICE_ACCOUNT` |

`local` needs `LOCAL_AGENT_DIR` set — there is no in-process agent to fall back on, and a step whose runtime resolves to `local` without it fails with a configuration error rather than running something different from production. Definitions written before this — `default_runtime: local` was the old inline LangGraph agent — need switching to `k8s`.

### Runners: agents on users' machines

A **runner** is [acp-web-proxy](https://github.com/comtihon/acp-web-proxy) on a
machine carrier cannot reach (a laptop, a VM behind NAT), offering the coding
agents installed there (Claude Code, Codex, Gemini CLI) to carrier. Ask Claude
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
runners from a single replica.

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

#### Runner versions (acp-web-proxy updates)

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

##### Auto-update (new releases)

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

### Usage limits (ACP agents)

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

### Concurrency limits (agent runtimes)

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

### Two images: `slim` and `full`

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

---

## Data Sources

A data source is a declarative definition of a remote HTTP or GraphQL API plus the named operations that can be invoked on it. Definitions live in MongoDB (`data_source_definitions`) and are managed through `/api/v1/datasources`, the chat assistant, or copilot_ui.

```yaml
id: github
name: GitHub
kind: http                       # http | graphql
base_url: https://api.github.com
auth:                            # secret values stored in the definition; API responses redact them
  type: bearer                   # bearer | basic | header | none
  token: <token value>           # basic: username/password; header: header_name/value
default_headers:
  Accept: application/vnd.github+json
timeout_seconds: 30
retries:
  attempts: 3
  backoff: 0.5
cache:
  ttl_seconds: 60                # 0 disables caching
operations:
  - name: list_repos
    method: GET
    path: /users/{params.owner}/repos
    params:
      - name: owner
        type: string
        required: true
    mapping: "[].{name: name, full_name: full_name}"   # JMESPath
    paginate:
      type: page                 # cursor | page | offset
      param: page
      max_pages: 5
  - name: repo_languages
    method: GET
    path: /repos/{list_repos.full_name}/languages      # DAG reference → fan-out
  - name: delete_repo
    method: DELETE                                     # gated: needs approval at run time
    path: /repos/{list_repos.full_name}
    destructive: true                                  # optional override; omit to let the verb decide
```

**DAG references.** Templates resolve `{params.<name>}` from the caller's inputs and `{<operation>.<field.path>}` from another operation of the same source. Field paths are JMESPath. The referenced operations form the dependency closure of the call: they run level by level with `asyncio.gather` and are memoised per request, so a diamond DAG calls each upstream exactly once. Unknown references, self-references and cycles are rejected at save time with HTTP 422.

**Fan-out.** When a referenced upstream result is an array, the dependent operation runs once per element (bounded by an `asyncio.Semaphore`) and returns `[{"<field>": <element value>, "result": <call result>}, ...]`. An operation may bind at most one array upstream; a second one raises at runtime.

**Pagination** runs before dependents see a result: `cursor` follows `cursor_path` (JMESPath) and sends it back as `param`; `page` sends a 1-based page number; `offset` sends the number of items already fetched. Looping stops on an empty page, a missing cursor, or `max_pages`. List pages are concatenated. When an operation has no `mapping`, set `items_path` (JMESPath to the items array in the raw page response) so pagination can detect an empty page and concatenate results — without it, a dict-shaped response never looks "empty" and looping silently runs to `max_pages`.

**Cache** is in-memory and keyed by `(source id, operation, resolved params, resolved upstream/fan-out refs)` — so an operation whose template binds an upstream operation's result gets a distinct cache entry per upstream value — with a monotonic-clock TTL. Expired entries are dropped on access and swept opportunistically once the cache grows past a size threshold. **Auth** env vars are read at execution time and merged over `default_headers`.

**MCP endpoint.** Every `<source> x <operation>` pair is exposed as an MCP tool `ds_<source_id>_<operation>` on a streamable-http server mounted at `/mcp/datasources`. The tool's input schema contains the operation's declared `params` only — upstream dependencies stay invisible. The backend registers this as the `datasources` MCP integration, so agents pick the tools up automatically; the server is connected lazily in the background after startup and re-published on every CRUD change (`MCP_DATASOURCES_ENABLED`, `MCP_DATASOURCES_URL`, `MCP_DATASOURCES_API_KEY`).

**Workflow step.** The same executor is reachable from a workflow:

```yaml
- id: fetch_repos
  type: data_source
  source: github
  operation: list_repos
  params:
    owner: "{repo_owner}"
  output_key: repos
```

Errors are captured as `{"error": "..."}` under `output_key` so the next step can react.

### Deletion approvals

A workflow author writes a delete operation by hand; a workflow *run* executes it against real data, sometimes against a row count nobody predicted. Every destructive data-source call is therefore held until somebody approves it.

**What counts as destructive.** `DELETE` by default — the same verb the UI already paints red on the risk badge. An operation may override that with `destructive: true` (gates a `POST /purge`) or `destructive: false` (frees a `DELETE` that only clears a cache). GraphQL operations carry no method and are gated only when they say so.

**What happens.** The call is *previewed* instead of made: the dependency closure runs for real — those reads are what name the targets — and the destructive operation alone is held back, its request URLs rendered but never sent. That yields the number the whole feature turns on, `affected_rows`. A row is written to the `approvals` collection carrying the data source, the operation, the endpoint, the caller's inputs, the row count and a sample of the targets.

A preview that matches nothing (`affected_rows == 0`) runs unattended: asking someone to approve a no-op only teaches them to click Approve.

**Where it waits.** A `data_source` step raises a `datasource_approval` interrupt, so the run parks at `waiting_approval` and leaves memory — every surface that already resumes an approval resumes this one. An agent's MCP tool call has no checkpoint to interrupt into, so it blocks and polls (`APPROVAL_WAIT_TIMEOUT_SECONDS`); to the agent it looks like a slow tool. Either way the case is announced in `SLACK_APPROVALS_CHANNEL` with Approve / Reject buttons, and always appears in copilot_ui's Approvals panel. Without a Slack channel configured the gate still holds — copilot_ui is simply the only place to answer.

**Try run** is the one surface where the approver is already present: a person in the data-source editor, one click from deleting whatever the operation points at. Blocking that on a Slack round trip would make a delete endpoint untestable, so the gate is a two-step instead. The first `POST /datasources/try-operation` previews and refuses, answering `status: "confirmation_required"` with the row count and a sample of the targets; the editor puts that in front of the operator, and the retry carries `confirm_destructive: true` and runs.

That is a self-approval, and it is recorded as one — `surface: "try_run"`, decided by whoever clicked. Such cases stay in the audit trail and are **excluded from the decision history**, so an author cannot assemble the streak that grants the meta-LLM autonomy over their own delete by clicking Try run ten times.

**The meta-LLM.** Once a workflow has decided this operation before, and the workflow has `use_meta_llm` on, the meta-LLM reads that history and says what it would do. The recommendation rides on the Slack message and the approval panel; it does not decide, and it is stored on the case next to the human answer.

When the last `APPROVAL_AUTO_DECIDE_THRESHOLD` (default 10) decided cases on the same **workflow + data source + operation** all went the same way, the meta-LLM decides the next one itself — at that point asking again is asking a question whose answer is on record ten times over. Three limits keep that honest:

- Only decisions a *person* made extend a streak. The model reading its own output back as evidence would ratchet one early mistake into standing policy.
- A model that disagrees with the streak hands the case back to a human rather than either answer winning by default.
- An autonomous decision is announced with a countdown, not silently: until `APPROVAL_VETO_WINDOW_SECONDS` elapses anyone can cancel it from Slack or the UI.

Trust is scoped per workflow. Ten approvals earned in a nightly-cleanup workflow grant nothing to a delete operation in a workflow somebody wrote this morning.

**API.** `GET /api/v1/approvals` (the queue and the history), `GET /api/v1/approvals/pending/count`, `GET /api/v1/approvals/history?workflow_id=&datasource_id=&operation=` (past decisions plus the streak), `POST /api/v1/approvals/{id}/decide`, `POST /api/v1/approvals/{id}/veto`. Set `APPROVALS_ENABLED=false` to restore unattended deletes.

---

## Events

An event is a Google Cloud Pub/Sub topic a workflow can be triggered by. Definitions live in MongoDB (`event_definitions`) and are managed through `/api/v1/events`, the chat assistant, or copilot_ui.

```yaml
id: orders-events
name: Order events
description: Shop orders
topic: orders                    # short name, or projects/<p>/topics/orders
subscription: ""                 # blank: created on first use and saved back here
project_id: ""                   # blank: the backend-wide PUBSUB_PROJECT_ID
event_schema:                    # blank: every message starts a run
  type: object
  required: [order_id]
  properties:
    order_id: { type: string }
```

An event carries no base URL, credentials or operations — it is not called, it is subscribed to. `pubsub` trigger steps point at one with `event: <id>` instead of repeating the topic, schema and subscription in every workflow; see [`pubsub` — Google Cloud Pub/Sub trigger](#pubsub--google-cloud-pubsub-trigger).

**Names are checked.** `POST /api/v1/events` answers `409` when another event already uses the name, so the UI can offer to overwrite that one instead of quietly creating a second event nobody can tell apart. `PUT` is the overwrite.

**Events used to be data sources** with `kind: "pubsub"`. Creating one that way is now a `422`; `scripts/migrations/2026-08-19_move_pubsub_datasources_to_events.py` moves any that already exist (ids are preserved, so `datasource:` references keep resolving). Run it with `--apply` after deploying.

---

## API

```
# Workflows
GET    /api/v1/workflows                      list workflows
POST   /api/v1/workflows                      create workflow
GET    /api/v1/workflows/{id}                 get workflow
PUT    /api/v1/workflows/{id}                 update workflow
DELETE /api/v1/workflows/{id}                 delete workflow

# Runs
POST   /api/v1/workflows/runs                 start a run
GET    /api/v1/workflows/runs/{id}            get run status
GET    /api/v1/workflows/runs/{id}/trace      get LangSmith / token trace
POST   /api/v1/workflows/runs/{id}/approve    approve a paused run
POST   /api/v1/workflows/runs/{id}/reject     reject a paused run

# Agents
GET    /api/v1/agents                         list registered agents
POST   /api/v1/agents                         register an agent
GET    /api/v1/agents/{id}                    get agent definition
PUT    /api/v1/agents/{id}                    update agent definition
DELETE /api/v1/agents/{id}                    delete agent definition
GET    /api/v1/agent-runtimes/concurrency     holders and queue of limited agent runtimes

# Scripts (Python script library)
GET    /api/v1/scripts                        list scripts
POST   /api/v1/scripts                        create script (409 on name clash; `overwrite: true` to replace)
GET    /api/v1/scripts/{id}                   get script
PUT    /api/v1/scripts/{id}                   update script
DELETE /api/v1/scripts/{id}                   delete script

# Data sources
GET    /api/v1/datasources                    list data sources
POST   /api/v1/datasources                    create data source
GET    /api/v1/datasources/{id}               get data source definition
PUT    /api/v1/datasources/{id}               update data source definition
DELETE /api/v1/datasources/{id}               delete data source definition
GET    /api/v1/events                         list events
POST   /api/v1/events                         create event (409 on a duplicate name)
GET    /api/v1/events/{id}                    get event definition
PUT    /api/v1/events/{id}                    update event definition
DELETE /api/v1/events/{id}                    delete event definition
ALL    /mcp/datasources                       MCP (streamable-http) tools for all operations

# Data-source deletion approvals
GET    /api/v1/approvals                      list cases (status / workflow / datasource / run filters)
GET    /api/v1/approvals/pending/count        badge count for the dock rail
GET    /api/v1/approvals/history              past decisions on one workflow+source+operation, plus the streak
GET    /api/v1/approvals/{id}                 one case
POST   /api/v1/approvals/{id}/decide          approve or reject; resumes the run waiting on it
POST   /api/v1/approvals/{id}/veto            cancel an autonomous decision inside its veto window
POST   /api/v1/datasources/try-operation      dry-run one operation; a destructive one previews and refuses
                                              until the retry carries confirm_destructive

# Agent callbacks (called by running agent containers)
POST   /api/v1/runs/{id}/agent/output         deliver result, resume run
POST   /api/v1/runs/{id}/agent/progress       send progress / token update
POST   /api/v1/runs/{id}/agent/question       ask a clarifying question
GET    /api/v1/runs/{id}/agent/input          long-poll for answer to question
POST   /api/v1/runs/{id}/agent/reply          submit answer (from UI)

# Config
GET    /api/v1/llm/config/keys                list forwardable credential key names
GET    /api/v1/llm/providers                  list configured LLM providers

# Triggers
POST   /api/v1/webhooks/{workflow-id}         HTTP webhook trigger
POST   /api/v1/sentry/webhook             Sentry integration webhook (Sentry-Hook-Signature HMAC)

# Integrations
GET    /api/v1/integrations/sentry            effective Sentry settings, their source and status (super admin; no secret values)
PUT    /api/v1/integrations/sentry            store a UI override, used instead of the deployment's (super admin)
DELETE /api/v1/integrations/sentry            remove the override: the deployment's settings apply again (super admin)
GET    /api/v1/integrations/gbrain            effective gbrain settings, their source and status (super admin; never the API key)
GET    /api/v1/integrations/gbrain/brains     the configured brains the caller can reach, each with its status (any user)
GET    /api/v1/integrations/gbrain/teams/{id} one team's brain settings, like the global ones (super admin)
PUT    /api/v1/integrations/gbrain/teams/{id} store a team's UI override (super admin)
DELETE /api/v1/integrations/gbrain/teams/{id} remove it: the team's GBRAIN_TEAMS entry, else the global brain, applies (super admin)
PUT    /api/v1/integrations/gbrain            store a UI override, effective immediately (super admin)
DELETE /api/v1/integrations/gbrain            remove the override: the deployment's settings apply again (super admin)

# Approval callbacks (no auth)
POST   /api/v1/callbacks/{run-id}/approve
POST   /api/v1/callbacks/{run-id}/reject

# Caller
GET    /api/v1/me                             {sub, name, is_admin, is_super_admin, auth_enabled,
                                               team: {id, name, role} | null}

# Teams and users (see "Teams" below for who may call what)
GET    /api/v1/teams                          super admin: all; others: own team or []
POST   /api/v1/teams                          {name}                      super admin
PUT    /api/v1/teams/{id}                     {name}                      super admin
DELETE /api/v1/teams/{id}                     409 while resources are shared with it
PUT    /api/v1/teams/{id}/members/{sub}       optional {role: member|admin}
DELETE /api/v1/teams/{id}/members/{sub}
GET    /api/v1/users                          super admin: all; team admin: own team + users in no team

# Grants on datasources, agents, workflows (owner, team admin of its team, or super admin)
GET    /api/v1/{datasources|agents|workflows}/{id}/grants
GET    /api/v1/{datasources|agents|workflows}/{id}/grants/candidates   {users: [...], workflows: [...]}
POST   /api/v1/{datasources|agents|workflows}/{id}/grants   {grantee_type: user|workflow, grantee_id, access: read|read_write}
DELETE /api/v1/{datasources|agents|workflows}/{id}/grants/{grant_id}
```

### Ownership and visibility

Agents, data sources, library scripts and workflows are each `public`, `team`
or `private`, and owned by the user who created them (the token's `sub`). Every
response object — full and `view=summary` alike, and the workflow list —
carries `visibility`, `owner_id`, `owner_name`, `team_id`, `team_name` and
`can_edit` (computed for the caller). Create and update bodies accept an
optional `visibility` and, with `"team"`, an optional `team_id`; omitted on
create visibility defaults to `private` for a user, omitted on update it is
kept.

- **Private** resources are visible to their owner and to super admins only.
  To anyone else they do not exist: not listed, `404` by id, not offered to the
  chat agent or the management MCP tools, absent from the dynamic dispatcher's
  roster. A workflow's runs, traces, run data and approval cases follow the
  workflow's visibility — filtered in the Mongo query, so pages and totals count
  visible runs only, and a visibility or membership change applies at once.
- **Team** resources are visible to the members of one team (see below) as
  well. Members may *use* team agents, data sources and scripts in their
  workflows, and may *edit and run* team workflows. A team resource keeps its
  team when its owner leaves it; the owner still sees it, other leavers do not.
  `team_id` defaults to the caller's team (`422` without one); naming another
  team is `403` — except for a super admin, who may name any existing team
  (`422` if unknown, and `422` "team_id required" when they are in no team).
- **Editing** content is for the owner, a super admin, or — for team
  workflows — the team's members: `403` otherwise. **Deleting** and **changing
  visibility or team** is for the owner or a super admin only. Documents stored
  before ownership existed load as public and unowned, and stay editable by
  anyone with `WRITE`; narrowing one makes the caller its owner.
- **References** are checked on save (`422`). Scopes rank public > team >
  private, and a resource may only use what the caller can see and what is at
  least as widely visible as itself: a public resource uses public ones; a team
  resource uses public ones and its own team's; a private one uses public ones,
  its owner's team's, and its owner's private ones. Agent data source add-ons
  follow the same rules. Narrowing a resource (public → team → private, or to
  another team) is refused (`409`) while something it would break still uses
  it; a referrer the caller cannot see is not named.
- **Grants** open a team or private data source, agent or workflow to someone
  its visibility leaves out. They are stored on the resource (`grants`), so they
  can be listed and revoked there. A grant goes to a **user** — who then sees the
  resource and may use it in resources *private to them* (not team or public
  ones) — or to one **workflow**, which may use it whatever its scope while
  whoever edits it still cannot pick it anywhere else (e.g. team A's workflow
  calling team B's workflow or agent). What `access` means depends on the kind:
  - *data source*: `read` permits only operations that do not write
    (GET/HEAD/OPTIONS, GraphQL queries, BigQuery, or an operation marked
    `destructive: false`), `read_write` all of them. Enforced on save (`422`,
    workflow steps and agent add-ons alike) and when a workflow step runs,
    triggered runs included. Never lets the grantee edit the source.
  - *agent* / *workflow*: `read` is see, run and use; `read_write` also lets a
    user grantee edit it (not delete it, change its visibility or re-share
    it — it stays its owner's). A workflow grantee is use only (`read`; `422`
    otherwise).

  The owner, an admin of the resource's team, or a super admin grants and
  revokes; granting to someone who already holds a grant changes its level; a
  public resource, its owner, its team's members and a workflow already in
  scope need none (`409`). Revoking takes effect on the next save or run;
  deleting a workflow drops grants to it everywhere. Non-sharers never see the
  grant list — a user grantee sees `granted_access` on the resource. Pass
  `workflow_id` to `GET /datasources`, `/agents` or `/workflows` (and to
  `/datasources/{id}`, `/agents/{id}`) to also get what is granted to that
  workflow, each marked `granted_to_workflow`, when the caller can see it.
- **Super admins** are callers holding a role in `AUTH_SUPER_ADMIN_ROLES`
  (or, when that is empty, `AUTH_ADMIN_ROLES`), evaluated even when
  `AUTH_ENFORCE_PERMISSIONS` is off (in shadow mode every caller is *granted*
  every permission, which must not make every private resource visible). They
  work system-wide: every resource, team and run, whatever team they are in.
  ADMIN on its own (unsandboxed `python` steps) confers no visibility once
  `AUTH_SUPER_ADMIN_ROLES` is set. `/me` reports both: `is_admin` (ADMIN) and
  `is_super_admin`.
- **The management MCP static key** is nobody in particular: it sees and
  creates public resources only.
- **Without authentication** (`OAUTH_ENABLED=false`) there is no owner and all
  of this is a no-op. The platform itself — cron, Pub/Sub, webhooks, agent
  callbacks, the data sources MCP — likewise sees everything, so a triggered run
  of a private or team workflow resolves the resources it was saved with.
- **Script names** are unique within what one caller can see; ids stay global,
  so saving a name whose id belongs to a script you cannot see answers `409`
  ("id already taken") without saying whose.

### Teams

Teams live in carrier's own MongoDB (`teams`; membership on `users`), so they
work with any OIDC provider. Every authenticated caller is recorded in `users`
(name, email, last seen) — that is the list membership is managed from. A user
is in at most one team, or none, as a `member` or an `admin`; their team is
read on every request, so a change applies on their next one.

- **Super admin**: creates, renames and deletes teams (a team with resources
  shared with it cannot be deleted: `409`), and adds, moves (between teams),
  promotes and removes anyone.
- **Team admin** (`role: admin` in a team — a status only a super admin
  assigns, directly or through the login script): adds users who are in *no*
  team to their team as members (`409` for a user in another team — moving users
  between teams is a super admin's) and removes its members. Making, demoting or
  removing a team admin — themselves included — is a super admin's (`403`). Over
  the team's resources one extra right: changing the visibility of a resource
  shared with their team (not editing or deleting it).
- Everyone else: no user or team management; `GET /teams` shows their own team
  and its members.

The same operations are management MCP tools (and chat agent tools), with the
same rules: `who_am_i`, `list_teams`, `list_users`, `create_team`,
`rename_team`, `delete_team`, `set_team_member` (add a user to a team, or set
their role), `remove_team_member` and `set_resource_visibility` (public / team /
private, and which team, for a workflow, agent, data source or script). Grants
have three more: `list_resource_grants`, `grant_resource_access` (to a user or,
with `grantee_type="workflow"`, a workflow; `access` `read` or `read_write`;
granting again changes the level) and `revoke_resource_access` (by grantee or
grant id) — READ, WRITE and DELETE respectively, like their REST routes. Users
are named by email, name or id, teams by name or id; an ambiguous name is
answered with the candidates.

Membership can also be set automatically from the token by a
[login script](#login-script).

**User management** (for an admin screen):

| endpoint | who | what |
|---|---|---|
| `GET /users` | super admin: everyone; team admin: their team plus users in no team | `[{sub, name, email, team: {id, name, role} \| null, is_super_admin, roles, last_seen}]` (also the flat `team_id`, `team_name`, `team_role`) |
| `PUT /users/{sub}/team` | super admin | body `{team_id: string \| null, role: "member" \| "admin"}`: put the user in that team, or (`team_id: null`) in none. `404` for an unknown user or team. Not bound by the team-admin rules |
| `DELETE /users/{sub}` | super admin | `204`: forget the stored user and their membership. Their resources keep their owner id; if they call again they are recorded again, in no team |

`roles` and `is_super_admin` are what the user's most recent request was
authorized with — the effective roles, after any login script — recorded with
`last_seen` (at most once a minute per replica, at once when they change).
They are for display: every request is authorized from its own token.

### Login script

A deployment can supply a JavaScript function that the backend runs when a user
logs in, to turn whatever its identity provider puts in a token — groups,
custom claims, an email domain — into carrier's roles, profile and team. No
code change, and nothing provider-specific in this repository.

```js
// Example: groups claim -> roles, department claim -> team.
function onLogin(ctx) {
  const groups = ctx.claims.groups || [];
  const result = {
    roles: groups.filter((g) => g.startsWith("carrier-")),
  };
  if (ctx.claims.department) {
    result.team = {
      name: ctx.claims.department,
      role: groups.includes("carrier-team-leads") ? "admin" : "member",
    };
  }
  return result;
}
```

Configure it inline with `AUTH_LOGIN_SCRIPT`, or as a file with
`AUTH_LOGIN_SCRIPT_PATH` (the Helm chart mounts `auth.loginScript` for you, see
[Deployment](#login-script-in-helm)). It only runs with `OAUTH_ENABLED=true`.
With no script configured (and none [stored](#editing-the-login-script-at-runtime))
nothing changes: roles come from the token.

**Input.** `onLogin(ctx)` receives:

| field | value |
|---|---|
| `ctx.claims` | the validated token's claims (or the userinfo response, for opaque tokens) |
| `ctx.user` | the stored user — `{sub, name, email, team}` with `team` `{id, name, role}` or `null` — or `null` on a first login |
| `ctx.teams` | every existing team, `[{id, name}]` |

**Output.** An object; every field is optional. Returning nothing, `null` or
`{}` changes nothing.

| field | effect |
|---|---|
| `roles` | array of strings. *Replaces* the roles read from the token for the role mapping, so `AUTH_ACCESS_ROLES` … `AUTH_SUPER_ADMIN_ROLES` apply to these. `[]` means no roles; leave it out (or `null`) to keep the token's roles. Roles the token carries that are in `AUTH_DENY_ROLES` are kept regardless, so a script cannot map a customer onto staff roles |
| `name`, `email` | non-empty strings. Replace the stored profile and what `/me` reports |
| `team` | `null`: in no team. `{name, role}` or `{id, role}`: in that team, `role` `"member"` (default) or `"admin"`. Leave it out to keep the stored membership, so teams can still be managed by hand |

A team named by `name` (exact match) that does not exist yet is created: the
script is configuration written by whoever deploys carrier, as trusted as the
role settings themselves. A team named by an `id` that does not exist is
logged and leaves the membership unchanged. A script that returns `team`
*owns* membership: a manual change holds only until that user's next login.
The team-admin rules of the API (a team keeps at least one admin) do not bind
the script.

**When it runs.** There is no login endpoint; a "login" is the first request
with a token this replica has not seen. The script runs then, its profile and
team changes are written, and its decision is cached (keyed by a hash of the
token, bounded in size) until the token expires — or for five minutes for
tokens with no `exp`. Every later request with that token reuses the cached
roles; a new token (a refresh) is a new login. A caller whose resulting roles
grant no access is refused and nothing is written for them. The management MCP
static API key never runs the script and keeps its fixed permissions (never
ADMIN or SUPER_ADMIN).

**Failure.** If the script throws, exceeds `AUTH_LOGIN_SCRIPT_TIMEOUT_MS` or a
64 MiB heap, or returns anything outside the contract above (an unknown field
included, so a typo cannot silently do nothing), the error is logged and that
login proceeds exactly as with no script: the token's own roles, profile and
membership untouched. Nothing is granted that the token itself would not grant,
and nobody is locked out by a broken script — unless the token carries no
usable roles, in which case they get none. A failure is retried after 30
seconds rather than cached until the token expires. A script that cannot be
loaded at all (unreadable file, syntax error, no `onLogin` function) fails
startup.

**Sandbox.** The script runs in an embedded V8 isolate (`mini-racer`): no
network, filesystem, process or module access, a fresh isolate for every run so nothing carries over between logins, and
`onLogin` must return synchronously (a promise is an error).

#### Editing the login script at runtime

Without `AUTH_LOGIN_SCRIPT` / `AUTH_LOGIN_SCRIPT_PATH`, a super admin can store
the script in MongoDB (`auth_settings` collection) and change it without a
redeploy. A configured script always wins and is read-only through the API.

| endpoint | what |
|---|---|
| `GET /auth/login-script` | `{source: "config" \| "db" \| "none", editable, script, timeout_ms, updated_at, updated_by, active, version}`. `active` is whether scripts run at all (`OAUTH_ENABLED`) |
| `PUT /auth/login-script` | body `{script: string \| null}`. The script must load and define `onLogin` (`400 {detail}` otherwise; at most 256 KiB). `null` or `""` disables it. `409` when `source` is `config`. Answers like `GET` |
| `POST /auth/login-script/test` | body `{script?, claims, sub?}`. A dry run that writes nothing: runs `script` (default: the active one) with `ctx.claims = claims`, `ctx.user` = the stored user `sub` (or `null`), `ctx.teams` = the real teams. Answers `{ok, result, error, duration_ms}` |

All three are for super admins only (`403`). The dry run's `result` is the
validated output — `roles`, `name`, `email`, `team` (`{id, name, role}` or
`null`) — plus `team_action` (`keep`, `clear`, `assign`, `create` for a team
named but not existing yet, `unknown_team` for an id that does not exist), and
what the caller would get: `effective_roles`, `permissions`, `is_super_admin`,
`admitted`.

Saving bumps a version on the stored document. The replica that saved drops
its cached login decisions at once; every other replica reads that version at
most every 3 seconds and recompiles only when it changed. Cached decisions are
keyed by version, so after a change every token's next request runs the new
script.

---

## Shared memory (gbrain)

Optional. Agents can read from, and when allowed write to, the company's shared
memory — a gbrain MCP server. It is configured by the deployment
(`GBRAIN_*` below) and/or in the UI (Administration → gbrain; see *Integration
settings: deployment vs UI* below). Until either configures it the feature is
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

---

## Sentry integration

Optional. Connects carrier to a Sentry **internal integration** so workflows can
start on Sentry issues and act on them. Configured, the workflow editor offers
two more nodes and the dock shows a Sentry icon (green: carrier can read the
organization; red: configured but unreachable, with the reason).

A DSN is not enough: it can only *send* events. Create the integration in
Sentry (Settings → Developer Settings → Custom Integrations → Internal
Integration) with the scopes `event:read`, `event:write`, `project:read`,
`org:read`, subscribe its webhook to **issue**, and set its Webhook URL to
`<BASE_URL>/api/v1/sentry/webhook`. Alert rules can also send to it
(`event_alert`).

**Where the settings live.** Settings saved in the UI override the
deployment's; without them the deployment's are used (see *Integration
settings: deployment vs UI* below).

* **Deployment** (Helm / env): put the two secrets in the chart's `secrets`
  (or in Secret Manager through `SECRET_REFS`) and the rest under `sentry:` in
  `values.yaml`. The UI shows these settings, the secrets only as "set by the
  deployment".
* **UI** (Administration → Sentry, super admins): every secret is stored either
  as **KMS ciphertext** (`SENTRY_SECRET_KMS_KEY`, else
  `INTEGRATION_SECRET_KMS_KEY`, else `DATASOURCE_SECRET_KMS_KEY`) or as a **Secret Manager reference** (bound to the
  Sentry host by `SECRET_HOST_BINDINGS`, like data source references). Nothing
  is stored in plaintext: without a KMS key a typed secret is refused. The
  ciphertext's additional authenticated data names the field and the Sentry
  host, so it can neither be swapped into the other field nor redirected to
  another host by editing the database; changing the URL's host needs the
  secrets re-entered. No API response ever carries a secret, decrypted values
  stay in process memory (60 s cache) and are registered with the secret
  masker, and `SENTRY_AUTH_TOKEN` / `SENTRY_CLIENT_SECRET` are never forwarded
  to agents.

| Variable | Default | Meaning |
|---|---|---|
| `SENTRY_URL` | `https://sentry.io` | `https://de.sentry.io` for the EU region, or a self-hosted host (https only; internal hosts need `EGRESS_ALLOWED_INTERNAL_HOSTS`) |
| `SENTRY_ORG` | — | organization slug |
| `SENTRY_AUTH_TOKEN` | — | internal integration token; secret. Set = Sentry configured by the deployment |
| `SENTRY_CLIENT_SECRET` | — | internal integration client secret, verifies `Sentry-Hook-Signature`; secret. Unset = no trigger |
| `SENTRY_SECRET_KMS_KEY` | `INTEGRATION_SECRET_KMS_KEY` | KMS key for Sentry secrets typed into the UI |
| `SENTRY_DEDUP_WINDOW_SECONDS` | `86400` | default dedup window of `sentry_trigger` steps |
| `SENTRY_TIMEOUT_SECONDS` | `15` | per-call timeout |

`GET /health/sentry` (unauthenticated, always 200): `{"status":
"not_configured" | "unavailable" | "ok", "detail"}`, cached 30 s; never reveals
the URL, organization or token.

### `sentry_trigger` — Sentry issue trigger

Entry-point step. Sentry sends every webhook of the integration to one URL;
carrier verifies the HMAC, normalizes the issue, and starts a run of **every
enabled workflow** whose `sentry_trigger` matches, **at most once per issue
and workflow within `dedup_window_seconds`** (claims in Mongo,
`sentry_trigger_dedup`, TTL-indexed; a run that cannot be saved gives its
claim back). A Sentry retry of the same delivery (`Request-ID`) never starts a
second run.

```yaml
- id: trigger
  type: sentry_trigger
  actions: [created, unresolved]   # default [created]; also resolved, assigned,
                                   #   ignored (archived), triggered (alert rule)
  projects: [backend]              # slugs or numeric ids; empty = all
  levels: [error, fatal]           # empty = all
  dedup_window_seconds: 86400      # default SENTRY_DEDUP_WINDOW_SECONDS; 0 = off
  output_key: sentry_issue         # default
```

`{sentry_issue}` holds `issue_id`, `short_id`, `title`, `culprit`, `level`,
`status`, `project`, `project_id`, `permalink`, `action`, `resource`,
`environment`, `event_id`, `triggered_rule` (the last three from alert rules).

### `sentry` — one operation on one Sentry issue

Uses the integration's credentials, so a workflow needs no `http_call` +
`python` glue and never holds a Sentry token.

```yaml
- id: link
  type: sentry
  operation: link_pr                 # get_issue | get_latest_event | update_status |
                                     #   assign | comment | link_pr
  issue_id: "{sentry_issue.issue_id}"  # default
  pr_url: "{fix.pr_url}"             # link_pr: comments the PR link on the issue …
  status: resolvedInNextRelease      # … and optionally sets a status
  text: "Fix proposed by carrier"    # comment / link_pr
  # assignee: team:42                # assign ("" unassigns)
  output_key: sentry_link            # {ok, operation, issue_id, result}
  ignore_errors: false               # true: store {ok: false, error} instead of failing
```

Example — Sentry issue to fix PR:

```yaml
steps:
  - {id: trigger, type: sentry_trigger, projects: [backend], levels: [error, fatal]}
  - {id: event, type: sentry, operation: get_latest_event, output_key: sentry_event}
  - id: fix
    type: claude-agent
    agent_id: bugfixer
    github_repositories: [acme/backend]
    user_template: |
      Fix Sentry issue {sentry_issue.short_id}: {sentry_issue.title} ({sentry_issue.permalink}).
      Latest event: {sentry_event.result}
      Reproduce it with a test, fix it, open a PR and return {"pr_url": ...}.
    output_mapping: {pr_url: pr_url}
  - {id: approve, type: human_approval}
  - {id: link, type: sentry, operation: link_pr, pr_url: "{pr_url}", status: resolvedInNextRelease}
```

### Integration settings: deployment vs UI

Sentry and gbrain (*Shared memory* above) are configured the same way:

* The **deployment** (Helm / env / Secret Manager) may configure them. The UI
  (Administration → Sentry / gbrain, super admins only) shows that
  configuration with its source; secrets are never shown, only *set by the
  deployment*.
* A super admin can **override** it in the UI. The override replaces the
  deployment's configuration as a whole and is used from then on (at once on
  the replica that saved it, within a minute on the others). Deployment
  secrets are never copied into the database, so the first override needs
  every secret the deployment sets entered again (or cleared explicitly).
* **Removing** the override (DELETE; *Revert to deployment config* in the UI)
  makes the deployment's configuration apply again; without one the
  integration is off.
* A broken override (a secret KMS refuses, an unreadable reference, a URL no
  longer allowed) reports `unavailable`; it never silently falls back to the
  deployment's configuration.
* Typed-in secrets are stored as KMS ciphertext (`INTEGRATION_SECRET_KMS_KEY`,
  falling back to `DATASOURCE_SECRET_KMS_KEY`; Sentry also honours
  `SENTRY_SECRET_KMS_KEY`), bound by its additional authenticated data to the
  integration, the field and the target host. The alternative is a Secret
  Manager reference bound to that host in `SECRET_HOST_BINDINGS`. Without a KMS
  key a typed secret is refused. No API response carries a secret.

| Variable | Default | Meaning |
|---|---|---|
| `INTEGRATION_SECRET_KMS_KEY` | `DATASOURCE_SECRET_KMS_KEY` | KMS key for secrets typed into the integration settings (Helm: `integrations.kmsKey`) |

---

## Add-ons

### Slack approvals

Set `SLACK_BOT_TOKEN`, `SLACK_SIGNING_SECRET`, and `SLACK_APPROVALS_CHANNEL` to send approval requests to a Slack channel. The `human_approval` step's `notify` block targets Slack via webhook or the bot token.

### LangSmith tracing

Set `LANGCHAIN_TRACING_V2=true` and `LANGCHAIN_API_KEY` to send all LLM calls to LangSmith. The LangSmith run URL is included in the run trace response (`GET /runs/{id}/trace`).

### OpenHands code execution

Set `OPENHANDS_BASE_URL` and `OPENHANDS_API_KEY` (set `OPENHANDS_MOCK_MODE=false`) to enable the `execute` step type, which delegates coding tasks to an OpenHands instance.

### Custom LLM providers

`LLM_INTEGRATIONS` accepts a JSON array of OpenAI-compatible endpoints:

```bash
LLM_INTEGRATIONS='[{"name":"ollama","base_url":"http://localhost:11434/v1","default_model":"llama3","api_key_env":"OLLAMA_API_KEY"}]'
LLM_PROVIDER=ollama
```

Any entry can be referenced by name in workflow steps via `llm_provider: ollama`.

---

## Deployment (Helm)

The chart in `helm/` renders the deployment, service, ingress, config/secret env wiring and a namespaced RBAC Role that lets the backend manage agent pods.

### ServiceAccount and cloud identity

By default the chart creates a ServiceAccount named after the release and runs the pod as it. That account carries no cloud identity, so anything reaching a cloud API from inside the pod (`gcloud`, Cloud Logging, Pub/Sub) has none either. Two ways to give it one:

```yaml
# Annotate the chart's own account — GKE Workload Identity needs a matching
# workloadIdentityUser binding for serviceAccount:<project>.svc.id.goog[<ns>/<name>]
serviceAccount:
  annotations:
    iam.gke.io/gcp-service-account: my-gsa@my-project.iam.gserviceaccount.com
```

```yaml
# Or run under an account managed elsewhere (terraform, for instance). The
# chart then creates no ServiceAccount, and both the deployment and the
# RoleBinding for the agent-manager Role point at this name.
serviceAccount:
  create: false
  name: langgraph-backend
```

Either way the chart's Role and RoleBinding keep their release-derived names, so the agent-manager permissions follow whichever account the pod actually uses.

### Zero-secret deployment

Every step below is behind a flag whose default keeps the previous behaviour.
Recommended order: 1 → 2 → 3 → 4 → 5 → 6; each step can be rolled back by
unsetting its flag.

1. **Secrets at time of use** (`SECRETS_SOURCE=gsm`). The backend reads each
   secret from Google Secret Manager with its Workload Identity when it is
   needed and keeps it in memory for `SECRETS_CACHE_TTL_SECONDS` (default 300).
   `SECRET_REFS` maps the env name the code uses to a Secret Manager secret:
   `{"ANTHROPIC_API_KEY": "anthropic-api-key", "SERVICE_AUTH_PRIVATE_KEY":
   "service-auth#key", "X": "projects/p/secrets/x/versions/3"}` (`#prop` reads
   one JSON property, `@version` pins a version). Managed names are never read
   from the environment, so they can be removed from the Kubernetes Secret. The
   service account needs `roles/secretmanager.secretAccessor` on each secret.
   Values are registered with the secret masker.
2. **Data source credentials as references**
   (`DATASOURCE_SECRET_STORAGE=protected`). `auth.from_config` (a config / env
   name) or `auth.secret_ref` (a Secret Manager secret) is stored instead of the
   value and resolved per request, subject to `SECRET_HOST_BINDINGS`. A value
   typed into the UI is encrypted with Cloud KMS (`DATASOURCE_SECRET_KMS_KEY`,
   additional data = the bound host) and stored as `secret_enc`. Existing
   documents: `scripts/migrations/2026-12-10_datasource_secrets_to_references.py`
   (dry run by default; `--map <ds>=<CONFIG_NAME>`, `--map-ref
   <ds>=<secret>`, `--encrypt-unmapped`, `--verify`, `--apply`). Rotate the
   migrated credentials afterwards — their old plaintext copies may persist in
   backups.
3. **MongoDB without a password** (`MONGODB_AUTH=gcp-oidc`,
   `MONGODB_OIDC_AUDIENCE=<audience>`): MONGODB-OIDC with the pod's Workload
   Identity (`ENVIRONMENT:gcp`). `MONGODB_URI` then carries only the host. In
   Atlas: add a Workload Identity Federation provider (issuer
   `https://accounts.google.com`, audience as configured, user claim `sub`),
   connect it to the organisation/project, and create a database user of type
   *Federated (workload)* whose name is the Google service account's unique ID
   (`<provider-id>/<numeric-sa-id>`), with the same roles as the password user.
   Verify, then disable the password user.
4. **Credential broker** (`MCP_BROKER_ENABLED=true` plus
   `AGENT_GRANT_KMS_KEY_VERSION` — an `EC_SIGN_P256_SHA256` key the backend may
   `signerVerifier` — or `AGENT_GRANT_SIGNING_KEY`). Agents get one grant per
   step, bound to the run, the agent and (step 5) its identity, listing the MCP
   servers + tools and LLM providers + models it may use, valid until the step
   ends (at most `AGENT_GRANT_MAX_TTL_SECONDS`, 12h). MCP servers that carry a
   credential are reached at `/mcp/proxy/<name>` (stdio servers run inside the
   backend; `broker: direct` opts a server out, `allowed_tools` caps its
   tools); LLM SDKs get `ANTHROPIC_BASE_URL` / `<NAME>_BASE_URL` pointing at
   `/llm-proxy/<provider>` and the grant as API key (`allowed_models` caps the
   models). Each proxied call logs one `broker_audit` line (run, agent,
   server/provider, tool/model, outcome; no arguments or bodies). Runners never
   receive raw MCP tokens, with or without the broker.
5. **Agent identity** (`agentIdentity.enabled: true` in the chart,
   `AGENT_IDENTITY_REQUIRED=true`). Cluster agents send a projected
   ServiceAccount token (audience `AGENT_IDENTITY_AUDIENCE`, default `carrier`,
   short expiry) as `X-Carrier-Agent-Token`; the backend checks it with a
   TokenReview and accepts it only from the pod of the helm release it created
   for that run (UID-matched), running an image in
   `AGENT_IMAGE_DIGEST_ALLOWLIST`. Runners register a P-256 device key
   (`device_key` JWK when enrolling, or `PUT /api/runners/self/device-key`;
   rotating needs a proof from the old key) and sign every broker request with
   a DPoP-style `X-Carrier-Proof` JWS (`htm`, `htu`, `iat`, `jti`, `ath`).
   Without the flag, requests without proof are accepted and logged as
   `unverified`, so agents can be migrated one by one. Runners enrolled before
   this need to register a device key (or re-enroll).
   The client side lives in acp-web-proxy (the agent pod's entrypoint and the
   runner): it routes broker URLs through a loopback forwarder that adds the
   token or the proof. `agentIdentity.enabled` also sets
   `AGENT_IDENTITY_POD_TOKENS=true`, which deploys helm agents with
   `agentIdentity.enabled=true` and `agentIdentity.audience` (pi-cloud-agent's
   chart then mounts the token). Order: chart `agentIdentity.enabled: true`
   (RBAC + tokens) → check the `broker_audit` lines show `pod:`/`runner:`
   identities instead of `unverified` → set `AGENT_IMAGE_DIGEST_ALLOWLIST` →
   `AGENT_IDENTITY_REQUIRED=true`. A presented token or proof is always
   verified, so agents must not send tokens before the RBAC exists.
   The shared memory bridge (`/mcp/brain`) applies the same rule: a brain
   grant is re-signed with the step's binding (`cnf`) once its pod or runner is
   known, and every request is checked like a broker request (the proof's `ath`
   is over the brain grant). Each request logs a `brain_audit` line with the
   run, agent and `identity` (`pod:…`, `runner:…` or `unverified`).
   The data sources bridge (`/mcp/datasources`) does the same for data source
   grants and logs a `datasource_audit` line (run, agent, granted `sources`,
   `bound_to`, `identity`, `outcome`). The bridge's static key
   (`MCP_DATASOURCES_API_KEY`) is the backend's own loopback client, not an
   agent credential, and is not subject to this check.
   The agent callback routes (`/api/v1/runs/{run_id}/agent/{output,question,input,progress}`,
   used by HTTP-protocol agent servers; ACP agents report over their socket)
   take a per-step callback grant (`cbg1`, in `agent_config.callback_grant`,
   sent as `Authorization: Bearer`) bound to the step's pod like the other
   grants; `client/agent_server` also sends the pod token from
   `CARRIER_AGENT_TOKEN_FILE` when that file exists. A grant must name the run
   in the path and allow the callback kind. Each callback logs a
   `callback_audit` line (`run_id`, `step_id`, `kind`, `auth`: `grant` /
   `run_id-only` / `none`, `identity`, `outcome`). While
   `AGENT_CALLBACK_GRANT_REQUIRED` and `AGENT_IDENTITY_REQUIRED` are off, a
   callback without a grant is still accepted, unless a grant was already
   presented for that run step (no downgrade). Turn
   `AGENT_CALLBACK_GRANT_REQUIRED=true` on once no `callback_audit` line shows
   `run_id-only` any more.
6. **GitHub through a GitHub App** (`GITHUB_APP_ID`,
   `GITHUB_APP_INSTALLATION_ID`, `GITHUB_APP_KMS_KEY_VERSION`; MCP integration
   with `"auth": "github_app"`). The App's private key lives in Cloud KMS
   (import it as `RSA_SIGN_PKCS1_2048_SHA256`); the backend has KMS sign the App
   JWT and exchanges it for a one-hour installation token, optionally narrowed
   to the step's `github_repositories` (`owner/name` or `name`, within the
   installation's owner). Three consumers:
   - agents reach a `github_app` MCP server only through the broker, which
     holds the token;
   - the backend's own MCP client (workflow LLM steps) sends a current token on
     every request and re-mints it before expiry or after a 401;
   - git / `gh` inside the agent: an `AGENT_TOOLS` env entry
     `{"github_app": true}` (optionally `"permissions": {"contents": "write",
     "pull_requests": "write"}`) replaces `{"from_config": "<PAT>"}`. Carrier
     mints the token when the agent starts, narrowed to the step's
     `github_repositories` when it lists any (installation-wide otherwise),
     and registers it with the secret masker:

     ```json
     {"github": {"bash_match": "^\\s*(git|gh)\\b",
                 "env": {"GIT_TOKEN_GITHUB_COM": {"github_app": true},
                         "GITHUB_TOKEN": {"github_app": true}}}}
     ```

     The token is not refreshed: agent steps have no wall-clock limit, so a
     step that runs longer than an hour loses git / `gh` access through it
     and must be split. Without the `GITHUB_APP_*` settings, or if GitHub
     refuses the mint, the variable is left unset with a warning and the step
     still runs. Step-level `env_vars` do not accept `github_app` — workflow
     authors cannot mint App tokens; operators grant them through
     `AGENT_TOOLS`.

Also: `AGENT_HELM_CHART_ALLOWLIST` limits the charts a helm agent may deploy,
`AGENT_HELM_REGISTRY_LOGIN_ALLOWLIST` the OCI registries the backend logs helm
in to with its own token (default: none); agent `helm_values` that set
identity, mounts, env, privileges or placement are ignored, and setting a
chart or its values needs ADMIN. Connecting a runner needs ADMIN unless
`ACP_RUNNER_ENROLL_ROLES` says otherwise (`["*"]`: anyone with WRITE).

### Login script in Helm

Set `auth.loginScript` to the script's source. The chart renders it into a
ConfigMap, mounts it read-only at `/etc/carrier/auth/login.js`, points
`AUTH_LOGIN_SCRIPT_PATH` at it, and rolls the pods when it changes (the script
is loaded at startup). Empty (the default) renders nothing.

```yaml
auth:
  loginScript: |
    function onLogin(ctx) {
      return { roles: ctx.claims.groups || [] };
    }
config:
  AUTH_LOGIN_SCRIPT_TIMEOUT_MS: "500"   # optional
```

---

## Step outputs in object storage

Every step's output is written to the data stream store (GCS when
`STREAM_BACKEND=gcs`) under the run's folder, `runs/<run_id>/<step_id>[-<n>].md`:
a short markdown header (step, type, run, iteration, timestamp) followed by the
values in one fenced ```` ```json ```` block that parses back exactly. Workflow
state, the LangGraph checkpoint, `run.state` and `run.step_outputs` keep a
reference instead of the value:

```json
{"__ref__": true, "uri": "gs://bucket/runs/r1/plan.md", "key": "runs/r1/plan.md",
 "field": "plan", "bytes": 48213, "sha256": "…", "kind": "dict", "items": 12, "preview": "…"}
```

Steps never fetch anything themselves: before a node runs, the engine resolves
the references the step needs (keys named in its templates, `when`, params,
route conditions; python / agent steps get every reference, up to
`STEP_INPUT_HYDRATE_MAX_BYTES`) and passes the hydrated state in. `run.step_inputs`
records only the keys a step referenced, compacted — never a full state
snapshot. Old runs with inline values load and resume unchanged.

`GET /api/v1/workflows/runs/{id}` resolves small references inline for display;
`GET /api/v1/runs/{id}/outputs` lists the files and
`GET /api/v1/runs/{id}/outputs/{file}.md[?field=<key>]` downloads one. Deleting
a run deletes its folder.

