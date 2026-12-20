# Sentry integration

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
deployment's; without them the deployment's are used (see [Integration settings: deployment vs UI](configuration.md#integration-settings-deployment-vs-ui)).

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
| `SENTRY_RECONCILE_INTERVAL_SECONDS` | `1800` | how often `reconcile: true` triggers look at unresolved issues |
| `SENTRY_RECONCILE_MAX_ISSUES` | `100` | unresolved issues read per pass (one page, max 100) |

## Default workflows

The first time Sentry is configured (settings saved in the UI, or at startup
when the deployment configures it), carrier creates the
[Sentry pack](integration-packs.md)'s default workflows, **disabled**:

| id | does |
|---|---|
| `sentry-fix-pr` | on a new or reopened `error` / `fatal` issue of any project: reads the latest event, has the built-in agent `carrier-default` fix it with a pull request against the repository's default branch, then links the PR on the issue (`link_pr`) or comments why there is none |

Turn it on under Administration → Sentry, edit it like any workflow (e.g.
narrow `projects`, set `github_repositories` or a `runtime` on the `fix`
step), and use **Recreate default workflows** to go back to the shipped
version. A default workflow has no owner, so `carrier-default` runs inside
carrier on its configured LLM unless the step names a runtime. Like every
integration workflow it is visible to super admins only.

`GET /health/sentry` (unauthenticated, always 200): `{"status":
"not_configured" | "unavailable" | "ok", "detail"}`, cached 30 s; never reveals
the URL, organization or token.

## `sentry_trigger` — Sentry issue trigger

These two nodes are listed with all the others in the [node reference](nodes.md#sentry_trigger).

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
  reconcile: false                 # true: retry failed runs without a new webhook
```

### `reconcile: true` — retry without a new webhook

A Sentry issue sends `created` once. When the run it started fails, nothing
retries it. With `reconcile: true` the trigger reconciler, every
`SENTRY_RECONCILE_INTERVAL_SECONDS` (30 min) and on one replica, reads the
organization's unresolved issues (`is:unresolved`, up to
`SENTRY_RECONCILE_MAX_ISSUES`, oldest first), keeps those the step's
`projects` and `levels` match, and starts the workflow for an issue as the
webhook would have (the same `sentry_issue` shape, action `created`, or
`unresolved` when the step listens only to that), when:

- no run of the workflow is active for the issue, and its last run failed or
  there was none (a `completed`, `rejected` or `cancelled` run is left
  alone: the workflow decided);
- the step's dedup window has passed (the same claim as the webhook);
- no agent the workflow runs is waiting out a usage limit, and fewer than
  `RECONCILE_CONCURRENCY` (1) reconciler runs of the workflow are active.

After `RECONCILE_MAX_ATTEMPTS` (3) failed reconciler runs for one issue it
comments once on the issue ("carrier gave up after N attempts: <last error>,
needs a human") and stops. A webhook that starts a run (a regression) or a
successful run resets the count. Whether carrier already opened a pull
request is not checked: a run that opened one completed, so it is not
retried. Status: `GET /api/v1/integrations/reconcile`, see
[GitHub](github.md#reconcile-self-healing-of-failed-runs).

```yaml
- id: trigger
  type: sentry_trigger
  actions: [created]
  projects: [backend]
  levels: [error, fatal]
  reconcile: true
```

`{sentry_issue}` holds `issue_id`, `short_id`, `title`, `culprit`, `level`,
`status`, `project`, `project_id`, `permalink`, `action`, `resource`,
`environment`, `event_id`, `triggered_rule` (the last three from alert rules).

## `sentry` — one operation on one Sentry issue

Uses the integration's credentials, so a workflow needs no `http_call` +
`python` glue and never holds a Sentry token.

```yaml
- id: link
  type: sentry
  operation: link_pr                 # get_issue | get_latest_event | update_status |
                                     #   assign | comment | link_pr
  issue_id: "{sentry_issue.issue_id}"  # default: <the sentry_trigger's output_key>.issue_id,
                                     #   then trigger_payload.issue_id
  pr_url: "{fix.pr_url}"             # link_pr: comments the PR link on the issue …
  status: resolvedInNextRelease      # … and optionally sets a status
  text: "Fix proposed by carrier"    # comment / link_pr
  # assignee: team:42                # assign ("" unassigns)
  output_key: sentry_link            # {ok, operation, issue_id, result}; default the step id
  ignore_errors: false               # true: store {ok: false, error} instead of failing
```

The default `issue_id` follows the workflow's `sentry_trigger` step, under
whatever `output_key` it uses. A run started by hand has no Sentry issue: the
step then fails with `no Sentry issue id: … rendered empty` instead of calling
Sentry with an empty id; set `issue_id` to test such a workflow manually. With
`ignore_errors: true` that failure, like any Sentry error, is stored as
`{ok: false, error}`, the step shows `failed` and the run ends
`completed_with_errors`. Every operation's result, `comment` included, is kept
under `output_key` (the step id when unset).

Example — Sentry issue to fix PR:

```yaml
steps:
  - {id: trigger, type: sentry_trigger, projects: [backend], levels: [error, fatal]}
  - {id: event, type: sentry, operation: get_latest_event, output_key: sentry_event}
  - id: brief
    type: llm
    user_template: |
      Write a short task for an engineer: reproduce Sentry issue
      {sentry_issue.short_id} ({sentry_issue.title}, {sentry_issue.permalink})
      with a test, fix it and open a pull request. Latest event:
      {sentry_event.result}
    output_key: task
  - id: fix
    type: claude-agent
    agent_id: bugfixer               # its system prompt says how to work
    github_repositories: [acme/backend]
    input_mapping: {task: task, sentry_issue: issue}
    output_mapping: {pr_url: pr_url}
  - {id: approve, type: human_approval}
  - {id: link, type: sentry, when: approved, operation: link_pr, pr_url: "{pr_url}", status: resolvedInNextRelease}
```
