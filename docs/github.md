# GitHub integration

Optional. Connects carrier to a **GitHub App** so that carrier receives signed
GitHub events and acts on repositories with short-lived installation tokens:
merge, comment, label, create branches and pull requests. Any number of
organizations can install the App; nobody copies a token or sets up a webhook
by hand. Routing rules (Administration → GitHub → Routing rules) decide what an
event does: start a carrier workflow, or the built-in **auto-merge**.

It is also the App behind the GitHub MCP server (`"auth": "github_app"`, via
the credential broker and the backend's MCP client) and `{"github_app": true}`
agent tokens (*GitHub through a GitHub App* in [Deployment](deployment.md)).
All of them use the integration's **effective** App: the one saved here (also
when created with the one-click flow below, key KMS-encrypted) or else the
deployment's `GITHUB_APP_*`. No `GITHUB_APP_*` env is needed for them. The
installation a token is minted in:

- the connected installation on the account that owns the step's
  `github_repositories` (`owner/name`; all must have one owner, else the mint
  fails with a clear error);
- else `GITHUB_APP_INSTALLATION_ID`, for a deployment-configured App only;
- else, when the step names no repositories, the only connected installation
  (with several connected, name the repositories).

Tokens are minted only for installations connected here and not suspended
(the deployment's `GITHUB_APP_INSTALLATION_ID` is trusted as configured).
Saving or removing the App here takes effect within a minute.

## Create the GitHub App: one click (default)

Every carrier deployment has its own GitHub App. A carrier super admin creates
it from **Administration → GitHub → Create GitHub App**, using GitHub's
[App manifest flow](https://docs.github.com/en/apps/sharing-github-apps/registering-a-github-app-from-a-manifest):

1. Optionally enter the **organization** to create the App in (blank: your
   personal account; creating it in an organization needs its owner, or an
   App manager), the **App name** (default `carrier (<host>)`; App names are
   unique across GitHub, at most 34 characters) and whether the App is
   **installable on any account** (default off: only on the owner account).
2. Click **Create GitHub App**. carrier builds the manifest from `BASE_URL`
   (webhook `<BASE_URL>/api/v1/integrations/github/events`, setup URL
   `<BASE_URL>/api/v1/integrations/github/setup` with *Redirect on update*,
   the permissions and events listed below) and your browser posts it to
   GitHub's *New GitHub App* page, where you confirm the name and create it.
3. GitHub sends you back to carrier, which exchanges GitHub's one-time code
   (valid one hour) for the App's ID, slug, private key, webhook secret and
   OAuth client ID and secret, and stores them as the UI settings: the key and
   both secrets KMS-encrypted, never returned by the API or logged. The page
   then shows **Install on GitHub** (see *Connect GitHub* below, step 2).

The flow needs a KMS key for typed-in secrets (`GITHUB_SECRET_KMS_KEY`, else
`INTEGRATION_SECRET_KMS_KEY`, else `DATASOURCE_SECRET_KMS_KEY`); without one
the button is disabled, because the private key would have nowhere safe to
go. `BASE_URL` must be the URL GitHub reaches carrier at.

The link to GitHub carries a `state`: its claims (initiating admin, owner,
hosts, expiry) are encrypted with that KMS key, bound to carrier's host; it
expires after an hour and works once. The callback
(`/api/v1/integrations/github/manifest/callback`) has no carrier login, so
this state is what authenticates it. carrier refuses to create an App while
one is configured (in the UI or by the deployment) unless the admin ticks
**Replace the configured App**; installations of the old App are not moved
(remove them, and uninstall the old App on GitHub). A refused callback
returns to the UI at `#github-app-error` (the reason is in carrier's log); a
GitHub App created by a refused callback stays on GitHub, delete it there.

GitHub Enterprise Server: the flow uses `GITHUB_WEB_URL` / `GITHUB_API_URL`
(or the hosts the request names), so the App is created on that server.

## Create the GitHub App by hand (fallback)

When the one-click flow does not fit (no KMS key for typed-in secrets, the
App key held in Cloud KMS, or an App that already exists), create it on GitHub
→ *Settings → Developer settings → GitHub Apps → New GitHub App* (an
organization's: *Organization settings → Developer settings*):

| Field | Value |
|---|---|
| Homepage URL | carrier's URL |
| Setup URL | `<BASE_URL>/api/v1/integrations/github/setup`; tick **Redirect on update** |
| Request user authorization (OAuth) during installation | optional. With it (and the client ID and secret in carrier), the setup callback also checks that the installing user can see the installation |
| Webhook | **Active**. URL `<BASE_URL>/api/v1/integrations/github/events`; secret: a long random string (`openssl rand -hex 32`), also entered in carrier |
| Repository permissions | **Contents** read & write, **Pull requests** read & write, **Checks** read-only, **Commit statuses** read-only, **Metadata** read-only (mandatory), **Dependabot alerts** read-only |
| Subscribe to events | **Check run**, **Check suite**, **Pull request**, **Push**, **Dependabot alert** (`installation` and `installation_repositories` are always sent) |
| Where can this GitHub App be installed? | *Only on this account* unless other organizations should install it |

The permissions and events are the ones the one-click manifest asks for
(`app.infrastructure.github.manifest`, `APP_PERMISSIONS` / `APP_EVENTS`; a
test keeps this table in step). Then *Generate a private key*. Either import it into Cloud KMS as an
asymmetric signing key (`RSA_SIGN_PKCS1_2048_SHA256`) and give carrier the key
version, so the key never reaches carrier, or paste the PEM into carrier's UI,
where it is stored KMS-encrypted. Both the App ID and the slug (the last part
of `https://github.com/apps/<slug>`) are on the App's page. Both URLs are shown,
ready to copy, on carrier's GitHub page.

## Connect GitHub (a carrier super admin, three steps)

1. **Administration → GitHub**: *Create GitHub App* (above) fills in the
   settings. With an App made by hand, enter its App ID, slug, KMS key version
   (or the private key) and webhook secret and *Save*. Then *Test connection*
   (carrier reads `GET /app` with the App JWT and lists the App's installations).
2. Click **Install on GitHub**. GitHub's install page opens; pick the
   organization and the repositories.
3. GitHub sends you back to carrier, which stores the installation (account,
   repository selection, repositories) and lists it. Done: events of those
   repositories now reach carrier.

The install link carries a `state` signed with a key derived from the webhook
secret; it expires after an hour and works once. On the callback carrier reads
the installation from GitHub with the App JWT, so an installation of another
App, or one nobody started from carrier, is refused. A repository selection
changed later on GitHub (*Redirect on update*) refreshes a connected
installation. `installation` / `installation_repositories` events keep the
stored state in sync (repositories added or removed, suspended, uninstalled);
events of installations carrier never connected are acknowledged and ignored.
*Remove* stops carrier acting on an installation; uninstall the App on GitHub
to revoke its access.

## Events

`POST /api/v1/integrations/github/events` verifies `X-Hub-Signature-256`
(HMAC-SHA256 of the raw body with the webhook secret, constant-time compare;
no webhook secret means every event is refused), drops a redelivered
`X-GitHub-Delivery` (`GITHUB_DELIVERY_DEDUP_SECONDS`, 3 days), answers at once
and routes in the background. Each event becomes one subject per thing a rule
can act on:

* `check_run` / `check_suite` (`completed` only): one per pull request the
  check ran for, or one for the branch when it ran for none (a red build on
  `staging`). Cloud Build's GitHub App posts its builds as check runs;
* `pull_request`, `push` (branches only), `dependabot_alert`.

Every subject has the same keys: `event`, `action`, `repo`, `branch`, `sha`,
`conclusion`, `check_name`, `check_url`, `pr_number`, `pr_title`, `pr_url`,
`pr_author`, `base_branch`, `head_branch`, `labels`, `update_type`,
`update_type_source`, `alert_*`, `installation_id`, `delivery_id`.

## Routing rules

Rules are checked **in order; the first enabled rule that matches decides**.
Every filter is optional (empty: any): `events`, `actions`, `repos`
(`owner/name`, globs), `branches` (a pull request's **base** branch, otherwise
the event's branch; globs), `conclusions`, `authors` (pull request author),
`update_types`, `pull_request` (`true`: pull request subjects only, `false`:
none). The action is `workflow` (start `workflow_id`, at most once per rule,
repository, pull request or branch, and commit within `dedup_window_seconds`,
default `GITHUB_DEDUP_WINDOW_SECONDS` = 1 h) or `auto_merge`.

```yaml
rules:
  - {name: merge green deps, events: [check_run, check_suite], conclusions: [success],
     branches: [staging], authors: ["dependabot[bot]", "carrier-bot[bot]"],
     update_types: [patch, minor], action: auto_merge}
  - {name: escalate major, events: [check_run], conclusions: [success], update_types: [major],
     authors: ["dependabot[bot]"], action: workflow, workflow_id: review-major-update}
  - {name: fix red PR, events: [check_run], conclusions: [failure], pull_request: true,
     branches: [staging], action: workflow, workflow_id: fix-pr}
  - {name: red staging, events: [check_run], conclusions: [failure], pull_request: false,
     branches: [staging], action: workflow, workflow_id: fix-staging}
auto_merge:
  base_branches: [staging]
  authors: ["dependabot[bot]", "carrier-bot[bot]"]
  update_types: [patch, minor]
  merge_method: squash
dependabot_groups: {minor-and-patch: minor}
```

**Auto-merge** merges only when all of these hold on the pull request as
GitHub reports it at that moment: open, not a draft, not reported
unmergeable; the base branch is in `auto_merge.base_branches` (never `main` or
`master`, which the policy refuses to store and the action refuses to merge
into); the author is in `auto_merge.authors`; the update type is patch or
minor; and the head commit's checks are green (at least one check run or
commit status; every check run completed with success, neutral or skipped; no
failing or pending commit status). It merges with the head SHA pinned, so a
push after the check makes GitHub refuse the merge. Anything else is logged
as a refusal and nothing is merged.

**Update type** (most reliable first): the `update-type:
version-update:semver-*` entries Dependabot writes into the head commit (the
largest of all updated dependencies); a Dependabot group listed in
`dependabot_groups` (named in the title, "Bump the *minor-and-patch* group
…", or the branch, `dependabot/<ecosystem>/<group>-<hash>`); the title "Bump
X from a to b". Anything unclear is **major**, so it is never auto-merged
(versions below 1.0: a change of the first non-zero component is major).

## `github_trigger` — a workflow started by a rule

Put it first in a workflow a rule starts; it republishes the subject:

```yaml
steps:
  - {id: trigger, type: github_trigger}      # output_key: github_event (default)
  - id: fix
    type: claude-agent
    agent_id: bugfixer
    github_repositories: [acme/api]
    user_template: |
      {github_event.check_name} failed on {github_event.pr_url} ({github_event.check_url}).
      Fix the pull request branch {github_event.head_branch}, or explain why a human must.
```

## Settings

Settings saved in the UI override the deployment's, exactly as for Sentry
(*Integration settings: deployment vs UI* in [Configuration](configuration.md)): secrets are KMS ciphertext
(`GITHUB_SECRET_KMS_KEY`, else `INTEGRATION_SECRET_KMS_KEY`, else
`DATASOURCE_SECRET_KMS_KEY`) bound to the field and the API host, or Secret
Manager references bound to that host; no API response carries one; decrypted
values are registered with the secret masker and never forwarded to agents.
Installation tokens are cached until five minutes before they expire and
never logged. The routing policy is stored separately (no secrets) and stays
when the credentials override is removed.

| Variable | Default | Meaning |
|---|---|---|
| `GITHUB_APP_ID` | — | App ID (shared with the MCP / agent token use) |
| `GITHUB_APP_KMS_KEY_VERSION` | — | KMS key version holding the App key (shared) |
| `GITHUB_APP_PRIVATE_KEY` | — | PEM App key, only without a KMS key version; secret |
| `GITHUB_APP_SLUG` | — | `https://github.com/apps/<slug>`; needed for *Install on GitHub* |
| `GITHUB_APP_WEBHOOK_SECRET` | — | verifies `X-Hub-Signature-256` and signs the install state; secret |
| `GITHUB_APP_CLIENT_ID` / `GITHUB_APP_CLIENT_SECRET` | — | optional OAuth credentials (installing-user check); the secret is secret |
| `GITHUB_API_URL` / `GITHUB_WEB_URL` | `https://api.github.com` / `https://github.com` | GitHub Enterprise Server hosts |
| `GITHUB_SECRET_KMS_KEY` | `INTEGRATION_SECRET_KMS_KEY` | KMS key for GitHub secrets typed into the UI |
| `GITHUB_DELIVERY_DEDUP_SECONDS` | `259200` | how long a delivery GUID is remembered |
| `GITHUB_DEDUP_WINDOW_SECONDS` | `3600` | default per-rule run dedup window; 0 = off |
| `GITHUB_TIMEOUT_SECONDS` | `15` | per-call timeout |
| `UI_BASE_URL` | `BASE_URL` | where the setup callback sends the browser back to (`/#github-setup-installed`, `-updated`, `-requested` or `-error`), and the *Create GitHub App* callback (`/#github-app-created` or `-error`); a refusal's reason is logged |

---
