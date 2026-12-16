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
