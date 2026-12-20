# Configuration

| Variable | Default | Description |
|---|---|---|
| `LLM_PROVIDER` | — | An `LLM_INTEGRATIONS` name (see [LLM integrations](#llm-integrations)), or `anthropic` / `openai` / `google` |
| `LLM_MODEL` | provider default | Model name override |
| `ANTHROPIC_API_KEY` | — | Required when `LLM_PROVIDER=anthropic` |
| `OPENAI_API_KEY` | — | Required when `LLM_PROVIDER=openai` |
| `GOOGLE_API_KEY` | — | Required when `LLM_PROVIDER=google` |
| `MONGODB_URI` | `mongodb://localhost:27017` | MongoDB connection string |
| `MONGODB_DATABASE` | `langgraph_backend` | Database name |
| `WORKFLOW_BACKEND` | `localfiles` | `localfiles` or `mongodb` |
| `GRAPH_DEFINITIONS_PATH` | `graphs` | Directory of YAML workflow files (localfiles backend) |
| `INTEGRATION_PACKS_PATH` | `graphs/integrations` (image: `/opt/carrier/integration-packs`) | Integration workflow packs, one folder per integration (see [Integration packs](integration-packs.md)) |
| `GBRAIN_TOKEN_URL` | unset | OAuth token endpoint of carrier's gbrain executor client; with `GBRAIN_CLIENT_ID` switches the global brain from `GBRAIN_API_KEY` to `client_credentials` (see [gbrain executor mode](gbrain.md#executor-mode-carrier-runs-gbrains-maintenance)) |
| `GBRAIN_CLIENT_ID` | unset | Client id of that OAuth client (gbrain grant profile `executor`) |
| `GBRAIN_CLIENT_SECRET` | unset | Its secret; never forwarded to agents |
| `GBRAIN_TOKEN_SCOPE` | `""` | Scopes asked for, space-separated (e.g. `read executor`); empty lets the endpoint decide |
| `GBRAIN_TOKEN_AUTH_METHOD` | `client_secret_basic` | `client_secret_basic` or `client_secret_post` |
| `GBRAIN_WAKE_SECRET` | unset | Shared secret of gbrain's signed wake push (`POST /api/v1/integrations/gbrain/wake`); unset refuses wake pushes; never forwarded to agents |
| `GBRAIN_CALL_OPERATIONS` | the executor contract's operations + read operations | Comma-separated allowlist of gbrain operations `gbrain_call` steps may call |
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
| `AUTH_ENFORCE_PERMISSIONS` | `false` | Enforce the role→permission model. Off = every authenticated caller has full access, and denials are only reported (see [Role-based permissions](access-control.md#role-based-permissions)) |
| `AUTH_PROJECT_ID` | — | Identity-provider project whose roles claim is read (machine tokens carry `urn:zitadel:iam:org:project:<id>:roles`) |
| `AUTH_ACCESS_ROLES` | `[]` | Roles allowed to reach the API at all. Allow-list: an unlisted role is denied |
| `AUTH_READ_ROLES` | `[]` | Roles granted READ (`GET`/`HEAD`/`OPTIONS`, and the `list_*` / `get_*` tools) |
| `AUTH_WRITE_ROLES` | `[]` | Roles granted WRITE (`POST`/`PUT`/`PATCH`, creates, updates, run control) |
| `AUTH_DELETE_ROLES` | `[]` | Roles granted DELETE (`DELETE`, and the `delete_*` tools) |
| `AUTH_ADMIN_ROLES` | `[]` | Roles granted ADMIN — `python` steps with `sandbox: false`, which run inside the backend process. Keep this narrowest |
| `AUTH_SUPER_ADMIN_ROLES` | `[]` → `AUTH_ADMIN_ROLES` | Roles granted SUPER_ADMIN — system-wide visibility (every private and team resource, every run) and team management. Empty falls back to `AUTH_ADMIN_ROLES`; set it when ADMIN is a broad operations role |
| `AUTH_DENY_ROLES` | `["CLIENT", "CLIENT_ADMIN", "CLIENT_PROJECT_MANAGER", "CLIENT_VIEWER", "ORG_USER_MANAGER"]` | Roles that deny everything, even alongside an allowed role — the customer roles of an identity provider shared with staff. Checked before the lists above, and against the token's roles even when a login script replaces them. `[]` disables it |
| `AUTH_LOGIN_SCRIPT` | — | JavaScript run when a user logs in, to derive their roles, profile and team from the token (see [Login script](access-control.md#login-script)) |
| `AUTH_LOGIN_SCRIPT_PATH` | — | Path to a file holding the login script, e.g. a mounted ConfigMap. Set this or `AUTH_LOGIN_SCRIPT`, not both: startup fails if both are set |
| `AUTH_LOGIN_SCRIPT_TIMEOUT_MS` | `1000` | Wall-clock budget for one run of the login script |
| `MANAGEMENT_MCP_API_KEY` | — | Static key for `/mcp/management`. Capped below ADMIN: a shared secret cannot be attributed to a person, so it can never create or change a data source (`base_url`, credentials) or submit an `http_call` step — both need ADMIN, i.e. a user token |
| `MCP_DATASOURCES_API_KEY_LOOPBACK_ONLY` | `true` | Accept the unscoped static `MCP_DATASOURCES_API_KEY` only from loopback (the backend's own MCP client). Agents use per-run grants and are unaffected; an off-pod caller presenting the static key gets 401. Set `false` only if `MCP_DATASOURCES_URL` points the backend at itself by a non-loopback address |
| `OPENHANDS_BASE_URL` | `http://openhands:3000` | OpenHands service URL |
| `OPENHANDS_API_KEY` | — | OpenHands auth token |
| `OPENHANDS_MOCK_MODE` | `true` | Return stub results instead of calling OpenHands |
| `STEP_OUTPUT_OFFLOAD` | `true` | Write every step output to the stream store as `runs/<run_id>/<step_id>[-<n>].md` and keep only references in state, the checkpoint and the run document (see [Step outputs](deployment.md#step-outputs-in-object-storage)) |
| `STEP_OUTPUT_INLINE_MAX_BYTES` | `256` | Outputs whose JSON is at most this size also stay inline (they are no bigger than their reference) |
| `STEP_INPUT_HYDRATE_MAX_BYTES` | `33554432` | Cap on stored outputs resolved into memory for one step before it runs |
| `STEP_OUTPUT_DISPLAY_MAX_BYTES` | `2097152` | Stored outputs a run API response resolves inline for display; the rest stay references with a `download_url` |
| `STATE_DIVERGENCE_PROBE` | `false` | Log every key where the runner's hand-merged run state disagrees with the LangGraph checkpoint. Diagnostic only — never writes — and costs one extra checkpoint read per node |
| `DOCKER_REGISTRY_USERNAME` | — | Registry username for pulling private images (DockerRuntime) |
| `DOCKER_REGISTRY_PASSWORD` | — | Registry password / token for pulling private images |
| `LOCAL_AGENT_DIR` | — (`/opt/pi-cloud-agent` in the `-full` image) | Path to a [pi-cloud-agent](https://github.com/comtihon/pi-cloud-agent) checkout. Required for the `local` agent runtime |
| `LOCAL_AGENT_COMMAND` | `node src/server.js` | Command that starts the local agent's HTTP server, run with `LOCAL_AGENT_DIR` as cwd |
| `META_LLM_PROVIDER` | — | LLM provider for post-agent analysis (an `LLM_INTEGRATIONS` name, or `anthropic` / `openai` / `google`; defaults to `LLM_PROVIDER`) |
| `META_LLM_MODEL` | `claude-haiku-4-5-20251001` | Model for post-agent meta-analysis (haiku recommended for cost/speed) |
| `ACP_RUNNERS_ENABLED` | `true` | Accept [runners](acp-agents.md#runners-agents-on-users-machines): machines connected with acp-web-proxy |
| `ACP_PROXY_REPO` | `comtihon/acp-web-proxy` | GitHub repository where a [runner version](acp-agents.md#runner-versions-acp-web-proxy-updates) tag is looked up when it is set without a commit |
| `PROXY_AUTO_UPDATE_ENABLED` | `true` | Run the [release watcher](acp-agents.md#auto-update-new-releases): new acp-web-proxy releases become the runners' default. `false`: the default moves only when an operator sets it |
| `PROXY_RELEASE_CHECK_INTERVAL_S` | `3600` | How often carrier asks GitHub for the latest acp-web-proxy release (min 60) |
| `DEFINITION_REPOS_ENABLED` | `true` | Git repositories of agents/workflows/pools/runners ([definition repositories](definition-repos.md)) |
| `DEFINITION_REPO_PRIVATE_HOSTS` | `[]` | Git hosts allowed to resolve to private addresses (a company git server) |
| `DEFINITION_REPO_GIT_TIMEOUT_S` | `120` | Timeout of one git fetch or push (10–900) |
| `DEFINITION_REPO_SECRET_KMS_KEY` | `INTEGRATION_SECRET_KMS_KEY` | KMS key for repository credentials typed into the UI |
| `DEFINITION_REPO_COMMIT_EMAIL` | `carrier@users.noreply.carrier` | Author email of commits written back to read-write repositories |
| `PROXY_RELEASE_SOAK_S` | `3600` | How old a release must be before carrier takes it |
| `PROXY_RELEASE_REQUIRE_BOT` | `true` | Take only releases published by `PROXY_RELEASE_BOT_LOGINS` (the release workflow) |
| `PROXY_RELEASE_BOT_LOGINS` | `["github-actions[bot]"]` | GitHub logins whose releases count |
| `ACP_RUNNER_ENROLLMENT_TTL_S` | `600` | How long a machine's approval number stays valid |
| `ACP_RUNNER_ENROLL_ROLES` | `[]` | Roles allowed to approve machines (on top of WRITE); empty = anyone with WRITE. Super admins always may |
| `RUN_RECOVERY_MAX_ATTEMPTS` | `3` | A run taken over (or resumed at startup) this many times in a row without finishing a step is failed instead, and its workflow disabled. `0` turns the guard off |
| `RUN_OWNERSHIP_ENABLED` | `true` | [Distributed run ownership](deployment.md#several-replicas-run-ownership-and-schedules): the replica executing a run holds a lease on it, run writes are fenced on the run's epoch, and a peer takes over a run whose lease ran out. `false`: no leases; each process resumes every run left running when it starts (one replica only) |
| `RUN_LEASE_TTL_S` | `60` | How long a run's lease lasts without a heartbeat; a replica that died mid-run is taken over this long (plus one sweep) after its last heartbeat |
| `RUN_HEARTBEAT_S` | `15` | How often the executing replica renews its run leases (keep well under the TTL) |
| `RUN_ACQUIRE_WAIT_S` | `15` | Longest a resume waits for another replica to let go of a run it is just pausing |
| `RUN_TAKEOVER_INTERVAL_S` | `15` | How often every replica looks for runs to take over |
| `RUN_UNOWNED_GRACE_S` | `60` | A running run with no lease at all (written before ownership existed, or left `running` by a resume that never claimed it) is taken over once it has not been written for this long |
| `SCHEDULE_POLL_S` | `5` | How often each replica polls the `schedules` collection for due cron fires and periodic jobs (also the worst-case delay of a fire) |
| `SCHEDULE_CLAIM_TTL_S` | `120` | A claimed fire whose replica stopped renewing the claim for this long is re-run by another replica, with the same fire key |
| `CRON_MISFIRE_GRACE_S` | `300` | A cron fire found later than this after its time is a misfire (`misfire: skip` drops it, `catch_up_once` runs it once); a step's `misfire_grace_s` overrides it |
| `INSTANCE_TAKEOVER_ENABLED` | unset: on on Cloud Run (`K_SERVICE` set) with `WORKFLOW_BACKEND=mongodb`, off elsewhere | The newest process claims a generation in MongoDB and older ones hand over (close runner sockets, exit), so one process serves runners and runs (see [Deployment](deployment.md#one-serving-instance-instance-takeover)). Keep it off on Kubernetes |
| `INSTANCE_TAKEOVER_POLL_S` | `5` | How often each process reads the generation document |
| `INSTANCE_TAKEOVER_HEARTBEAT_S` | `15` | How often the serving process refreshes its entry. An entry with no refresh for 2× this plus one poll counts as dead |
| `INSTANCE_TAKEOVER_CLAIM_DELAY_S` | `10` | Delay after startup before a process claims, so it already serves when the old one lets go |
| `INSTANCE_TAKEOVER_TRAFFIC_GATE` | `true` | While an older process is alive, claim only once a real request (not a probe, not a loopback self-call) has reached this process, i.e. traffic is routed here. Platform-agnostic, no extra permissions |
| `INSTANCE_TAKEOVER_PROBE_PATHS` | `["/health", "/ready"]` | Path prefixes of health/readiness probes, which do not count as traffic |
| `INSTANCE_TAKEOVER_CHURN_MAX_CLAIMS` | `4` | Churn breaker: more claims than this within the window and processes stop claiming and yielding (ERROR). `0` turns it off |
| `INSTANCE_TAKEOVER_CHURN_WINDOW_S` | `900` | Window of the churn breaker |
| `INSTANCE_TAKEOVER_KEY` | unset: `K_SERVICE` (Cloud Run), else `carrier` | Key of the generation document; carrier services sharing a database need different keys (set it outside Cloud Run) |
| `INSTANCE_TAKEOVER_HANDOVER_TIMEOUT_S` | `60` | Longest a new process waits for the old one to hand over before it runs startup recovery and its schedulers anyway |
| `ACP_RUNNER_WAIT_S` | `600` | How long a step waits for an offline runner (`agent_input.runner_wait_s` per agent) |
| `ACP_RUNNER_WORKSPACE_URL_TTL_S` | `86400` | Validity of the signed URLs a runner syncs an `s3`-addon workspace with (max 7 days; re-signed on every launch) |
| `UI_BASE_URL` | — | carrier-bridge URL; runners print `<UI_BASE_URL>/#approve-runner` as the approval link |
| `ACP_QUOTA_MAX_WAIT_S` | `86400` | Longest a step stays parked on an agent's usage limit (`agent_input.quota_max_wait_s` per agent) |
| `ACP_QUOTA_RETRY_S` | `1800` | Retry interval when an agent's limit gives no reset time |
| `USAGE_LIMIT_DEFAULT_TZ` | `UTC` | Time zone of a reset time given without one ("try again at 4:42 PM") when the runner reports none ([usage limits](workflows.md#usage-limits-pause-and-resume)) |
| `USAGE_LIMIT_RESUME_MARGIN_SECONDS` | `120` | Added to the reset time before an agent step or dynamic job runs again |
| `USAGE_LIMIT_BACKOFF_SECONDS` | `900` | First wait when a usage limit gives no reset time; doubles per consecutive wait |
| `USAGE_LIMIT_BACKOFF_MAX_SECONDS` | `14400` | Longest single backoff wait |
| `RECONCILE_ENABLED` | `true` | Run the trigger reconciler's passes ([GitHub](github.md#reconcile-self-healing-of-failed-runs), [Sentry](sentry.md#reconcile-true-retry-without-a-new-webhook)) |
| `GITHUB_RECONCILE_INTERVAL_SECONDS` | `900` | How often GitHub routing rules with `reconcile: true` are re-evaluated |
| `SENTRY_RECONCILE_INTERVAL_SECONDS` | `1800` | How often `sentry_trigger` steps with `reconcile: true` look at unresolved issues |
| `SENTRY_RECONCILE_MAX_ISSUES` | `100` | Unresolved Sentry issues read per reconcile pass (max 100) |
| `RECONCILE_MAX_ATTEMPTS` | `3` | Failed reconciler-started runs per pull request / issue before carrier gives up and comments |
| `RECONCILE_CONCURRENCY` | `1` | Reconciler-started runs of one workflow that may be active at once |
| `USAGE_LIMIT_MAX_WAIT_SECONDS` | `93600` | A usage-limit wait ending later than this after the limit was first hit is not taken; the step fails, saying why |

## Error reporting (Sentry SDK)

carrier can send its own unhandled exceptions and `ERROR` log records to a
Sentry project. This is separate from the [Sentry integration](sentry.md)
(`SENTRY_URL`, `SENTRY_ORG`, `SENTRY_AUTH_TOKEN`, `SENTRY_CLIENT_SECRET`),
which lets workflows read and update Sentry issues; either works without the
other, and they may point at different Sentry organisations.

| Variable | Default | Description |
|---|---|---|
| `SENTRY_DSN` | — (off) | DSN of the Sentry project carrier reports to. Empty turns error reporting off. Treated as a secret: masked in logs and outputs, never forwarded to agents, readable from Secret Manager via `SECRET_REFS` |
| `SENTRY_ENVIRONMENT` | `production` | Sentry environment of the events (`staging`, `home`, …) |
| `SENTRY_RELEASE` | carrier's version | Release the events are tagged with |
| `SENTRY_TRACES_SAMPLE_RATE` | `0` | Fraction (0–1) of requests sent as performance traces; `0` sends errors only |

What leaves the process: events are sent without PII (`send_default_pii`
off), without request bodies, cookies or query strings, without local
variables, and with credential headers (`Authorization`, `Cookie`, API key /
token / signature headers) removed. Every string of an event, breadcrumbs
included, is passed through the same secret masker as logs and run outputs
(every secret value carrier knows becomes `****`) and through the
credential-shape redactor. Only the FastAPI/Starlette and logging
integrations are enabled; the SDK's auto-enabled ones (HTTP clients, MongoDB,
LangChain) stay off, so prompts, queries and outbound requests are not
collected. A DSN that fails to initialise logs a warning and leaves reporting
off; it never stops carrier from starting.

## Docker runtime — private registry auth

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

## LLM integrations

`LLM_INTEGRATIONS` is a JSON array of OpenAI-compatible (or Anthropic) endpoints;
`LLM_PROVIDER`, `META_LLM_PROVIDER` and a step's `llm_provider` name one of them.

| Field | Default | Meaning |
|---|---|---|
| `name` | — | Provider name used everywhere else |
| `base_url` | — | Endpoint root (the client appends `/chat/completions`) |
| `default_model` | — | Model when the caller names none |
| `api_key_env` | `<NAME>_API_KEY` | Env / `SECRET_REFS` name of the key (`auth: api_key` only) |
| `allowed_models` | `["*"]` | fnmatch globs an agent may request through `/llm-proxy/<name>` |
| `api_style` | `auto` | `anthropic` or `openai` wire format for the proxy; `auto` infers it from the URL |
| `auth` | `api_key` | `api_key`: send the key above. `google_adc`: send a short-lived Google access token of the service's own identity — no key exists |

### Gemini on Vertex AI without a key (`auth: google_adc`)

Vertex AI serves an OpenAI-compatible Chat Completions endpoint. With
`auth: google_adc` the backend obtains an OAuth2 access token
(scope `https://www.googleapis.com/auth/cloud-platform`) from Application
Default Credentials — on Cloud Run / GKE that is the service's own service
account via the metadata server / Workload Identity. Tokens live about an hour;
they are cached in memory and refreshed five minutes before expiry, set on
every outbound request (never captured when a client is built), never logged,
and registered with the secret masker. Nothing is stored in Secret Manager or
the environment.

```bash
LLM_INTEGRATIONS='[{"name":"vertex","auth":"google_adc",
  "base_url":"https://aiplatform.eu.rep.googleapis.com/v1/projects/MY_PROJECT/locations/eu/endpoints/openapi",
  "default_model":"google/gemini-4-neon","allowed_models":["google/gemini-*"]}]'
META_LLM_PROVIDER=vertex
META_LLM_MODEL=google/gemini-4-neon
```

`base_url` is `https://<host>/v1/projects/<project>/locations/<location>/endpoints/openapi`,
with the host depending on the location:

| Location | Host |
|---|---|
| `global` | `aiplatform.googleapis.com` |
| multi-region `eu` / `us` | `aiplatform.eu.rep.googleapis.com` / `aiplatform.us.rep.googleapis.com` |
| a region, e.g. `europe-west4` | `europe-west4-aiplatform.googleapis.com` |

Model ids carry the publisher prefix (`google/gemini-...`). Check that the model
is offered in the chosen location. The service account needs
`roles/aiplatform.user` on the project (see [Deployment](deployment.md)).

Agents never receive the token: with `MCP_BROKER_ENABLED` they reach the
provider through `/llm-proxy/<name>` with their grant and carrier adds a
current Bearer; without the broker a `google_adc` provider is not handed to
agents at all. `GET /api/v1/llm/providers` reports `configured: true` for such an
integration without any key.

## Agent meta-analysis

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

## Integration settings: deployment vs UI

Sentry and gbrain ([Shared memory](gbrain.md)) are configured the same way:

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
