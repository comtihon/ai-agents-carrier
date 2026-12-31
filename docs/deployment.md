# Deployment (Helm)

The chart in `helm/` renders the deployment, service, ingress, config/secret env wiring and a namespaced RBAC Role that lets the backend manage agent pods.

Coming from the Python version, read [Moving to the Rust version](migration-to-rust.md) first.

## Images

| Tag | Contents |
|---|---|
| `v<version>` (`slim`) | the backend, `python3` for `python` steps, `helm`, `git`, `uvx` |
| `v<version>-full` | the same and a baked [pi-cloud-agent](https://github.com/comtihon/pi-cloud-agent), for the `local` agent runtime |

Both run as user 10001 with a read-only root filesystem, are built for
linux/amd64 only (the script sandbox filters that platform's system calls) and
start `carrier serve`. The other commands are `carrier check`, which reports what
is wrong with the configuration and the stored workflows without changing
anything, and `carrier healthcheck`. The images bring
`google-cloud-storage`, `google-auth` and `requests` for `sandbox: false` scripts;
`--build-arg SCRIPT_PACKAGES="…"` installs other Python packages instead.

Set `WORKFLOW_BACKEND: mongodb` in the chart's `config`, unless you only run workflows from
`graphs`. The default, `localfiles`, needs a writable, persistent mount at `/app/graphs`. The
chart has no value for one: `graphs` mounts a read-only ConfigMap there, and without it the
directory is read-only as well. Carrier then
[cannot create the default workflows](integration-packs.md#workflow-backends).

## ServiceAccount and cloud identity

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

## Namespaces for scripts and agents

By default script pods and Helm agents run in the release's namespace, and the
backend's Role there covers Secrets and deployments. To keep both away from
the backend's own credentials, give each a namespace:

```yaml
sandbox:
  namespace: carrier-sandbox
agents:
  namespace: carrier-agents
  allowedImages: [ghcr.io/comtihon/pi-cloud-agent]
  # Only when the release's namespace denies egress by default.
  allowBackendEgress: true
```

The backend then has no write rights in its own namespace. The two differ in
what they need: a script pod can reach no credential because none may exist in
`sandbox.namespace`, and Helm cannot work there, since it records its releases
in Secrets. In `agents.namespace`:

- only Secrets of Helm's release type can be created, and no pod may read a
  Secret, by volume or environment;
- agents run as `carrier-agent`, an account without permissions, cloud identity
  or API server token, under the Pod Security level `restricted`;
- only the backend reaches agents, on port 8000. Agents reach DNS, the backend
  and public addresses on `agents.egressPorts`: not each other, other
  namespaces, private networks or the metadata server;
- the backend manages deployments, services, config maps, volumes and Helm's
  Secrets, but cannot create pods, exec into them or change permissions.

The per-step grants an agent works with are in its pod's environment and so in
Helm's record too. Whoever may read Secrets or pods in this namespace can read
them until the step ends: treat read access to it like access to the agents.

The chart sets `AGENT_NAMESPACE`, `SCRIPT_SANDBOX_NAMESPACE` and
`AGENT_SERVICE_ACCOUNT`; remove them from `config`, whose values win. Agents
that used a cloud identity or the node's (a bucket through the metadata server)
lose it here. The rules need Kubernetes 1.30 and a network plugin that enforces
NetworkPolicy.

## Gemini on Vertex AI without a key

An LLM integration with `auth: google_adc` authenticates to Vertex AI with the
pod's (or Cloud Run service's) own service account; no API key is created,
stored or mounted. Grant that account `roles/aiplatform.user` on the project
that hosts the endpoint, e.g. in Terraform:

```hcl
resource "google_project_iam_member" "carrier_vertex" {
  project = var.project_id
  role    = "roles/aiplatform.user"
  member  = "serviceAccount:${google_service_account.carrier.email}"
}
```

and enable `aiplatform.googleapis.com` in that project. Helm:

```yaml
llmIntegrations:
  - name: vertex
    baseUrl: https://aiplatform.eu.rep.googleapis.com/v1/projects/MY_PROJECT/locations/eu/endpoints/openapi
    defaultModel: google/gemini-4-neon
    auth: google_adc        # no apiKeySecret
config:
  META_LLM_PROVIDER: vertex
  META_LLM_MODEL: google/gemini-4-neon
```

Outside GCP (local development) `gcloud auth application-default login`
provides the credential. Field reference and endpoint hosts per location:
[Configuration → LLM integrations](configuration.md#llm-integrations).

## Zero-secret deployment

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
   documents keep working; enter the credential again, as a reference, to replace
   it. For many at once there is a script that needs the Python version
   ([before the switch](migration-to-rust.md#scripts-of-the-python-version)).
   Rotate the credentials afterwards — their old plaintext copies may persist in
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
6. **GitHub through a GitHub App** (MCP integration with
   `"auth": "github_app"`). The App is the [GitHub integration](github.md)'s
   effective one: created in the UI (one-click manifest flow; private key
   stored KMS-encrypted) or set by the deployment (`GITHUB_APP_ID`,
   `GITHUB_APP_INSTALLATION_ID`, `GITHUB_APP_KMS_KEY_VERSION` with the key in
   Cloud KMS, imported as `RSA_SIGN_PKCS1_2048_SHA256`); UI settings win. The
   backend signs the App JWT (KMS, or the stored key) and exchanges it for a
   one-hour installation token, optionally narrowed to the step's
   `github_repositories` (`owner/name` or `name`). The installation is the
   connected one on the repositories' owner, else `GITHUB_APP_INSTALLATION_ID`
   (deployment App only), else the only connected one (see
   [GitHub](github.md)). Three consumers:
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
     and must be split. Without a usable App (none configured, or no
     installation to mint in), or if GitHub refuses the mint, the variable is left unset with a warning and the step
     still runs. Step-level `env_vars` do not accept `github_app` — workflow
     authors cannot mint App tokens; operators grant them through
     `AGENT_TOOLS`.
   - read-only git through the broker: `"git_read": true` on the `github_app`
     server in `MCP_INTEGRATIONS`. An agent that gets this server, in a step
     that lists `github_repositories`, may `POST
     /mcp/proxy/<server>/git-credentials` with its grant and receives a
     `contents: read` token for exactly those repositories, as git credential
     helper output. Unlike the `AGENT_TOOLS` route, nothing is handed over at
     start: the runtime's credential helper asks when git needs it, so the
     token stays out of the agent's context, its environment and run state.
     The endpoint refuses a caller that does not prove its identity (runner
     device-key proof or pod token) even when `AGENT_IDENTITY_REQUIRED` is
     off, a revoked or foreign grant, a step without `github_repositories`,
     and every method but `POST`; each call is one `broker_audit` line
     (`"kind": "git"`). Writes still go through the MCP tools. An acp-web-proxy
     with the git credential helper wires it up by itself (see its README); carrier marks
     such a server with `git_credentials` in `_meta.carrier.mcp_servers` and
     tells the agent in its system prompt. A token GitHub issued is valid for
     an hour and cannot be shortened; it ends with neither the step nor the run.

Also: `AGENT_HELM_CHART_ALLOWLIST` limits the charts a helm agent may deploy,
`AGENT_HELM_REGISTRY_LOGIN_ALLOWLIST` the OCI registries the backend logs helm
in to with its own token (default: none); agent `helm_values` that set
identity, mounts, env, privileges or placement are ignored, and setting a
chart or its values needs ADMIN. Connecting a runner needs ADMIN unless
`ACP_RUNNER_ENROLL_ROLES` says otherwise (`["*"]`: anyone with WRITE).

## Several replicas: run ownership and schedules

Every carrier replica serves the API, starts runs and takes part in
executing them. MongoDB decides who does what:

- **Run ownership.** The replica executing a run holds a lease on it
  (`owner_id`, `lease_expires_at` on the run, renewed every
  `RUN_HEARTBEAT_S`). Each change of hands raises the run's `epoch`, and every
  run write is conditional on the epoch the writer loaded, so a replica that
  lost a run can no longer write to it. A paused run (waiting for an approval
  or an agent) has no owner: the replica that receives the approval or the
  agent's callback claims it and resumes it, from the run's own definition
  snapshot and its checkpoint in MongoDB.
- **Takeover.** Every replica sweeps for running runs whose lease ran out
  (`RUN_TAKEOVER_INTERVAL_S`) and claims them one at a time; the claim is a
  compare-and-set, so one replica gets each. The previous owner, if it is
  only slow and not dead, notices at its next heartbeat or write and stops. A
  run taken over `RUN_RECOVERY_MAX_ATTEMPTS` times without finishing a step is
  failed and its workflow disabled. This replaces "resume every incomplete run
  at startup": a restarted single replica finds its own runs the same way.
- **Shutdown.** On SIGTERM a replica stops its runs and ends their leases at
  once, so a peer (or the next pod) resumes them on its next sweep; the
  crash-loop counter is not raised for a hand-over.
- **Terminate** takes the run from whichever replica executes it, which stops
  that execution.
- **Schedules.** Only `cron` triggers have times. Carrier's own periodic work
  (lost agents, volumes, warm pods, runner releases, ...) is started by them
  too, in workflows whose ids begin with `system-`; they are listed with the
  others and can be edited or switched off. Each replica looks for due times
  every `SCHEDULE_POLL_S`; a fire is claimed by exactly one, and its run carries
  `trigger_message_id` `cron:<workflow>:<step>:<fire time>`, unique per
  workflow, so a fire re-run after a replica died mid-fire starts no second
  run. Saving, disabling or deleting a workflow changes its schedules for
  every replica.

`replicaCount` in the Helm chart may be raised above 1 with these limits,
which still need one replica (or are not guaranteed with more):

- **Runner (acp-web-proxy) steps.** A runner's control socket is held by the
  replica it connected to. A run executing on another replica sees the runner
  as offline and its step fails (or waits for the runner to reconnect to that
  replica). Use one replica when workflows run on runners, until sockets are
  routed between replicas.
- **Dynamic job attempts and live agent questions** are driven by in-process
  hubs of the replica executing the parent run; they move with the run on a
  takeover (the attempts are closed and dispatched again), but a callback for
  them that lands on another replica is not routed to the owner.
- **Workflow registry.** Each replica keeps its own in-memory registry of
  workflow definitions, refreshed when that replica handles the save. Triggers
  read the stored definition, so they are not affected, but webhook and
  Pub/Sub entry points on other replicas may use the previous definition
  until they restart.
- **Pub/Sub subscriptions** are opened by every replica; Pub/Sub spreads the
  messages and the per-message `trigger_message_id` keeps one run per message.
- **Local stream store.** With `STREAM_BACKEND=local`, step outputs on disk are
  per pod; use `gcs` with several replicas.
- **In-memory checkpointer.** Without MongoDB checkpoints a paused run cannot
  move between replicas.

The pod gets `terminationGracePeriodSeconds` (90) to finish requests and hand
its runs over; the backend itself needs up to about 70 seconds. Killed earlier,
it leaves its runs to be found when their leases run out.

## Keeping the pod in place (cluster autoscaler)

The chart sets `podAnnotations` to
`cluster-autoscaler.kubernetes.io/safe-to-evict: "false"` by default, so the
GKE / cluster autoscaler does not delete the backend pod to scale its node down.
Each such move restarts the process: runs resume from their last finished
step, but every agent working at that moment is cancelled and its job starts
again (a coder or validator can lose many minutes of work). Override
`podAnnotations` in your values to change or drop it; the node then stays up as
long as the pod runs on it.

## One serving instance (instance takeover)

Carrier keeps the runners' sockets and the runs it executes in its own
process, so one process serves at a time (`replicaCount: 1`). On Kubernetes the
rollout stops the old pod. Cloud Run does not do this reliably: it counts an
open websocket as an in-flight request, so after a deploy the old instance
stays up, answering pings, until the runners' sockets close or the request
timeout ends (deleting the old revision does not stop it). The runners stay on
the old instance, and runs that start on the new one wait `ACP_RUNNER_WAIT_S`
for a runner that never comes.

The instance takeover fixes this through a generation counter in MongoDB
(one entry of `carrier_key_values` per carrier service, keyed by
`K_SERVICE` or `INSTANCE_TAKEOVER_KEY`, so two carrier services sharing a
database never displace each other):

1. `INSTANCE_TAKEOVER_CLAIM_DELAY_S` after startup the new process claims the
   next generation (atomic `$inc`, logged at INFO: `claimed generation N`).
   While an older process is still alive, it first waits until a real
   request has reached it, i.e. traffic is routed to it (see the traffic gate
   below).
2. It runs nothing in the background yet. Startup recovery and the schedulers
   (cron triggers, the waiting-agent watcher, the sweepers) wait until every
   older generation has handed over, has stopped sending heartbeats
   (`2 × INSTANCE_TAKEOVER_HEARTBEAT_S + INSTANCE_TAKEOVER_POLL_S`), or
   `INSTANCE_TAKEOVER_HANDOVER_TIMEOUT_S` has passed.
3. The old process reads the document every `INSTANCE_TAKEOVER_POLL_S`. When
   it sees the newer generation, it logs a WARNING (`generation N (revision …)
   superseded by generation N+1 …`) and then:
   - stops its schedulers and its Pub/Sub streams (the messages are not lost:
     unacked messages are redelivered);
   - closes runner control and data sockets with code 4000. acp-web-proxy
     reconnects and reaches the new process. New runner sockets are refused
     from then on;
   - resets the crash-loop counter of the runs it was executing: a hand-over
     is not a crash, so repeated deploys never quarantine a long run;
   - removes its generation from the live list. That is the acknowledgement
     the new process waits for;
   - exits the process. Cloud Run reaps the instance and
     does not start another, since the revision has no traffic.
4. The old process stops the runs it was executing and ends their leases
   (see [Several replicas](#several-replicas-run-ownership-and-schedules)), so
   the new process's takeover sweeper resumes them on its next pass, as after
   a crash: from the last finished
   step, and a runner step re-attaches to its ACP connection by its stored
   connection id and frame count (acp-web-proxy keeps the agent running and
   replays what was missed). Runs waiting for approval come back from their
   checkpoint, and pod agents that are still alive get reconnected.

The newest process always wins, a rollback to an older revision included. A
process never claims again after it has yielded. Two processes that start
together get different generations, and the higher one wins. On a graceful
shutdown (SIGTERM) a process also drops its generation, so its successor does
not wait.

`INSTANCE_TAKEOVER_ENABLED` unset turns the takeover on when `K_SERVICE` is
set (Cloud Run) and `WORKFLOW_BACKEND=mongodb`, and off everywhere else:
local runs, tests, Kubernetes. Leave it off on Kubernetes. A container that
exits there is restarted in the same pod, and that restarted process would
claim again and take the service back. Cost: one read of a single document
per `INSTANCE_TAKEOVER_POLL_S` per process, plus one write per
`INSTANCE_TAKEOVER_HEARTBEAT_S`.

### Traffic gate

While an older process is alive, a new process claims only after it has
served at least one real request: any HTTP request or websocket handshake
(UI polling, API calls, webhooks, a runner reconnecting) except health and
readiness probes (`INSTANCE_TAKEOVER_PROBE_PATHS`, prefix match, default
`/health` and `/ready`) and calls from a loopback address (carrier calling
itself). The platform routes such requests to an instance only once traffic
goes there, so this works the same on Cloud Run, Kubernetes and Docker, with
no platform API and no extra IAM.

Without the gate, a process that gets no traffic (a revision deployed with
`--no-traffic`, a new revision before traffic moves to it, a rolled-back
one) would make the serving instance exit; the platform would start a fresh
instance of the serving version (min instances), which claims back, and the
two would keep killing each other, abandoning their in-process runs every
time.

- Until the first request it logs once at INFO (`not claiming yet, no
  request has reached this instance yet`) and checks every poll, without a
  deadline. The old instance keeps serving meanwhile, which is the safe side.
- No older process alive (first deploy, the old one crashed or shut down):
  it claims at once, without waiting for a request.
- `INSTANCE_TAKEOVER_TRAFFIC_GATE=false` turns the gate off (claim after the
  delay).

Limits of the gate:

- A quiet service hands over only with the first request after the
  traffic switch. Until then the old instance keeps the runners and runs
  cron; that is harmless, as the work that needs the new instance (a
  webhook, a run started from the UI) is itself such a request.
- A request that reaches a process without traffic counts as traffic: a
  Cloud Run tag URL (preview), port-forwarding to a pod, a direct container
  port. Opening a tagged preview of carrier therefore makes it take over
  (the churn breaker below bounds the back-and-forth this can cause).
- Runner sockets alone do not move: runners stay on the old instance until
  it closes them, so they are not the first request on the new one.

### Churn breaker

If the generation advanced more than `INSTANCE_TAKEOVER_CHURN_MAX_CLAIMS` (4)
times within `INSTANCE_TAKEOVER_CHURN_WINDOW_S` (15 min), instances are
displacing each other. A process that sees this logs an ERROR (`Churn breaker
tripped`) and from then on neither claims (unless no older process is alive)
nor yields, until it restarts. Check the traffic split and the instances.
`0` turns the breaker off.

### Task failure

If the takeover task itself dies (a bug), the process logs an ERROR (`instance
takeover task ended unexpectedly`). If it had not gone active yet, it then
starts the schedulers and startup recovery as without the takeover, so the
service is never left without them.

Limits:

- Cloud Run must send all traffic to one revision, with `max-instances=1`. If
  traffic is split, instances of both revisions get requests and keep
  displacing each other until the churn breaker stops them.
- Between the claim and the hand-over (a few seconds, at most the claim delay
  plus one poll) both processes are up. Pub/Sub streams already run on both,
  but each message is still taken once.
- A step that ends during the old process's final seconds may still write
  its result after the acknowledgement. The new process reads the
  acknowledgement only on its next poll, so this window is normally closed
  by then. If it is not, the step is resumed again: steps must already
  tolerate that after a crash.
- A run whose old process died without handing over (killed, OOM) is
  resumed after the heartbeat timeout, exactly as before.

## Login script in Helm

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

## Step outputs in object storage

Every step's output is written to the data stream store (GCS when
`STREAM_BACKEND=gcs`) under the run's folder, `runs/<run_id>/<step_id>[-<n>].md`:
a short markdown header (step, type, run, iteration, timestamp) followed by the
values in one fenced ```` ```json ```` block that parses back exactly. Workflow
state, the checkpoint, `run.state` and `run.step_outputs` keep a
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
