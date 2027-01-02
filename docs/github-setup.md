# Set up GitHub, step by step

This guide connects one carrier deployment to GitHub through **its own GitHub
App**, from nothing to the first event arriving. The reference for every
setting, event key and routing rule is [GitHub integration](github.md).

## Why your own, private App

Every carrier deployment uses **its own** GitHub App:

* GitHub sends the App's webhooks to **one** URL, your carrier's
  `<BASE_URL>/api/v1/integrations/github/events`. An App shared by several
  carriers would deliver every installation's events to one of them only.
* The App's **private key** mints installation tokens for every account that
  installed it. It belongs to the carrier that uses it and to nobody else.

There is **no shared or public carrier App** to install from the Marketplace,
and you should not publish yours. Create it on your personal account or on
your organization and keep *Where can this GitHub App be installed?* at
**Only on this account**. To use carrier on another organization's
repositories, that organization creates its own App for its own carrier (or
you create the App in that organization, as its owner).

Two ways to create it:

| Path | When | Secrets end up |
|---|---|---|
| [A: one click](#path-a-one-click-from-carriers-ui) | carrier has a key for typed-in secrets: Cloud KMS, or a local one anywhere | in carrier's database, encrypted |
| [B: by hand](#path-b-by-hand-configured-through-the-environment) | no such key, or you want the key in env / a Kubernetes Secret | in carrier's environment |

Both need a carrier **super admin** and a `BASE_URL` that GitHub can reach
over HTTPS.

## Before you start

1. **`BASE_URL`** is the public URL of carrier's API, as GitHub reaches it
   (`https://carrier.example.com`, no trailing path). carrier builds the
   webhook and setup URLs from it. Check it from outside your network:

    ```bash
    curl -s https://carrier.example.com/health
    ```

2. **`UI_BASE_URL`**: set it when the UI (carrier-bridge) is served from
   another URL than the API. GitHub's redirects end there
   (`/#github-setup-installed`, `/#github-app-created`, …). Default:
   `BASE_URL`.
3. **No login in front of the callback paths.** GitHub calls these without
   carrier's login; they authenticate themselves (webhook signature, signed
   one-time `state`):

    | Path (under `BASE_URL`) | Called by |
    |---|---|
    | `POST /api/v1/integrations/github/events` | GitHub's webhook deliveries |
    | `GET /api/v1/integrations/github/setup` | the browser, after an installation |
    | `GET /api/v1/integrations/github/manifest/callback` | the browser, after *Create GitHub App* (path A) |

    An oauth2-proxy, IAP, Cloudflare Access or basic-auth in front of carrier
    must let these through.
4. **Who creates the App**: for your personal account, you; for an
   organization, an organization owner (or a member the owner made a *GitHub
   App manager*).

## Path A: one click from carrier's UI

Needs a key that encrypts typed-in secrets. Without Google Cloud, set
`INTEGRATION_SECRET_LOCAL_KEY` to the output of `openssl rand -base64 32`
([details](configuration.md#a-local-key-instead-of-cloud-kms)). With it, a Cloud
KMS key: `GITHUB_SECRET_KMS_KEY`, else
`INTEGRATION_SECRET_KMS_KEY`, else `DATASOURCE_SECRET_KMS_KEY`
(`projects/<p>/locations/<l>/keyRings/<r>/cryptoKeys/<k>`; carrier's service
account needs encrypt and decrypt on it). Without either the **Create GitHub
App** button is disabled: the private key would have nowhere safe to go. Use
[path B](#path-b-by-hand-configured-through-the-environment) then.

1. In carrier open **Administration → GitHub**.
2. Fill in **Create GitHub App**:

    | Field | Value |
    |---|---|
    | Organization | blank for your personal account, else the organization's login (`acme`) |
    | App name | default `carrier (<host>)`. Names are unique across all of GitHub, at most 34 characters |
    | Installable on any account | **leave off** (*Only on this account*) |

3. Click **Create GitHub App**. Your browser posts carrier's manifest to
   GitHub's *New GitHub App* page: name, webhook URL, setup URL, permissions
   and events are filled in. Check the name and click **Create GitHub App for
   …** on GitHub.
4. GitHub sends you back to carrier, which exchanges GitHub's one-time code
   (valid one hour) for the App's ID, slug, private key, webhook secret and
   OAuth client. The page shows the App and **Install on GitHub**.
5. Continue with [Install the App](#install-the-app-on-your-repositories). carrier
   creates no workflows by itself on this path: the page suggests to
   [set them up](#set-up-default-workflows).

If the page lands on `#github-app-error`, carrier's log says why (an expired
or reused link, an App already configured without *Replace the configured
App* ticked, …). An App GitHub created before the error stays on GitHub:
delete it there (*Settings → Developer settings → GitHub Apps → \<App\> →
Advanced → Delete GitHub App*) and start again.

## Path B: by hand, configured through the environment

For a deployment **without a key for typed-in secrets**, such as docker compose on a home
server, or when you want the App's secrets in env / a Kubernetes Secret.

### B1. Create the App on GitHub

Open *New GitHub App*:

* personal account: <https://github.com/settings/apps/new>
  (*Settings → Developer settings → GitHub Apps → New GitHub App*);
* organization: `https://github.com/organizations/<org>/settings/apps/new`
  (*Organization settings → Developer settings → GitHub Apps*).

Generate the webhook secret first and keep it for step B3:

```bash
openssl rand -hex 32
```

Fill in the form (`<BASE_URL>` is your carrier's, e.g.
`https://carrier.example.com`):

| Field | Value |
|---|---|
| GitHub App name | anything unique on GitHub, e.g. `carrier (home)` or `acme-carrier` |
| Homepage URL | `<BASE_URL>` |
| Callback URL | leave empty |
| Request user authorization (OAuth) during installation | optional; off is fine |
| Setup URL | `<BASE_URL>/api/v1/integrations/github/setup` |
| Redirect on update | **ticked** |
| Webhook → Active | **ticked** |
| Webhook URL | `<BASE_URL>/api/v1/integrations/github/events` |
| Webhook secret | the `openssl rand -hex 32` value |
| SSL verification | enabled |
| Where can this GitHub App be installed? | **Only on this account** |

**Repository permissions** (the ones carrier's one-click manifest asks for,
besides the optional Actions below;
everything else stays *No access*):

| Permission | Access | Used for |
|---|---|---|
| Contents | Read and write | branches, merges |
| Pull requests | Read and write | read, open, merge, comment on and label pull requests |
| Issues | Read and write | read, comment on and label issues; issue events |
| Checks | Read-only | check runs of a commit (auto-merge, `check_run` events) |
| Commit statuses | Read-only | the commit's combined status (auto-merge) |
| Metadata | Read-only | mandatory for every App |
| Dependabot alerts | Read-only | `dependabot_alert` events |

Optional extras:

| Permission | Access | Used for |
|---|---|---|
| Actions | Read and write | carrier [runs the checks of a base branch again](github.md#broken-base) before an agent works on a pull request that may not be the problem. Agents read runs and job logs (fix a red build from its log) and get no more than that. Read-only is enough for the logs |
| Workflows | Read and write | nothing by itself: carrier leaves it out of agents' tokens unless their [access level](github.md#agent-access-levels) names it. Carrier's own steps use it; [Dependabot, from zero](#dependabot-from-zero) says when it belongs here and when in an App of its own |

**Subscribe to events**: **Check run**, **Check suite**, **Pull request**,
**Push**, **Dependabot alert**, **Issues**, **Issue comment**. (Issues and
Issue comment only appear once the Issues permission is set;
`installation` / `installation_repositories` are always sent.)

Click **Create GitHub App**. On the App's page note:

* **App ID** (a number);
* the **slug**: the last part of the public link
  `https://github.com/apps/<slug>`;
* optionally **Client ID**, and a **client secret** (*Generate a new client
  secret*), only if you ticked *Request user authorization*.

Then, at the bottom of the same page, **Generate a private key**. GitHub
downloads `<slug>.<date>.private-key.pem` once; it cannot be downloaded
again (generate another one if it is lost, and delete the old one).

### B2. Give carrier the App's settings

| Variable | Value | Secret |
|---|---|---|
| `GITHUB_APP_ID` | App ID | no |
| `GITHUB_APP_SLUG` | slug | no |
| `GITHUB_APP_WEBHOOK_SECRET` | the `openssl rand -hex 32` value | **yes** |
| `GITHUB_APP_PRIVATE_KEY` | the whole `.pem` file, newlines included | **yes** |
| `GITHUB_APP_CLIENT_ID` / `GITHUB_APP_CLIENT_SECRET` | optional, only with *Request user authorization* | the secret: **yes** |

!!! warning "`GITHUB_APP_PRIVATE_KEY` must be the real multi-line PEM"
    carrier does **not** turn `\n` escapes back into newlines for this
    variable. A value on one line, with literal `\n` between the PEM's lines,
    fails with *the GitHub App private key is not a valid PEM RSA key*. Pass the file's
    content as it is, with its line breaks. That also rules out
    `docker run --env-file` and one-line `.env` entries.

**docker compose.** Keep the non-secret values wherever your carrier service
gets its environment (`.env`, `env_file`), and put the secrets into a
`docker-compose.override.yml` next to your `docker-compose.yml`, which
compose merges in automatically. The YAML block scalar (`|`) keeps the PEM's
line breaks:

```yaml
# docker-compose.override.yml   (chmod 600; never commit it)
services:
  carrier:                      # your carrier service's name
    environment:
      GITHUB_APP_ID: "123456"
      GITHUB_APP_SLUG: carrier-home
      GITHUB_APP_WEBHOOK_SECRET: 3f9c…   # openssl rand -hex 32
      GITHUB_APP_PRIVATE_KEY: |
        -----BEGIN RSA PRIVATE KEY-----
        <the .pem lines>
        -----END RSA PRIVATE KEY-----
```

```bash
chmod 600 docker-compose.override.yml
echo docker-compose.override.yml >> .gitignore    # if the directory is a git checkout
docker compose up -d carrier     # recreates the container; `restart` keeps the old env
```

Indent every PEM line by the same amount, and copy it whole, the `BEGIN` and
`END` lines included.

**Kubernetes (Helm chart).** The chart passes secrets as `secretKeyRef` env
vars (`secrets:` in `values.yaml`) and plain settings through its ConfigMap
(`config:`). `--from-file` keeps the PEM's newlines:

```bash
kubectl -n carrier create secret generic carrier-github \
  --from-file=GITHUB_APP_PRIVATE_KEY=./carrier-home.2026-12-19.private-key.pem \
  --from-literal=GITHUB_APP_WEBHOOK_SECRET="$(cat webhook-secret.txt)"
```

```yaml
# values.yaml
config:
  GITHUB_APP_ID: "123456"
  GITHUB_APP_SLUG: carrier-home
secrets:
  GITHUB_APP_PRIVATE_KEY:
    name: carrier-github
    key: GITHUB_APP_PRIVATE_KEY
  GITHUB_APP_WEBHOOK_SECRET:
    name: carrier-github
    key: GITHUB_APP_WEBHOOK_SECRET
```

`helm upgrade` rolls the pods when `config` changes; after changing only the
Secret, restart them (`kubectl rollout restart deployment/<carrier deployment>`). With
`SECRETS_SOURCE=gsm`, Secret Manager holds the same two secrets instead (a
secret's value is the PEM file as it is). On GCP you can also import the key
into Cloud KMS and set `GITHUB_APP_KMS_KEY_VERSION` instead of
`GITHUB_APP_PRIVATE_KEY`, so the key never reaches carrier (*Create the GitHub
App by hand* in [GitHub integration](github.md)).

### B3. Check carrier sees the App

1. Open **Administration → GitHub**. The settings show *set by the
   deployment* (secrets are never displayed).
2. Click **Test connection**. carrier signs a JWT with the private key, reads
   `GET /app` and lists the App's installations (none yet). An error here is
   almost always the key or the App ID, see
   [Troubleshooting](#troubleshooting).
3. The workflows carrier ships for GitHub are there now, **switched off**, with ids that
   start with `github-`. Nothing starts them until you
   [set them up](#set-up-default-workflows). If the App was also saved in the UI, that one
   counts, and they are not created.
4. Delete the downloaded `.pem` from your laptop once carrier has it (or keep
   it in your password manager, not in Downloads).

### B′. Optional: the manifest flow by hand

GitHub can also create the App from a manifest without carrier's button,
which fills in the form for you. Save this as `manifest.html`, replace
`carrier.example.com`, open it in a browser and submit:

```html
<form action="https://github.com/settings/apps/new" method="post">
  <!-- organization: https://github.com/organizations/<org>/settings/apps/new -->
  <input type="hidden" name="manifest" value='{
    "name": "carrier (home)",
    "url": "https://carrier.example.com",
    "hook_attributes": {"url": "https://carrier.example.com/api/v1/integrations/github/events", "active": true},
    "redirect_url": "https://carrier.example.com/",
    "setup_url": "https://carrier.example.com/api/v1/integrations/github/setup",
    "setup_on_update": true,
    "public": false,
    "default_permissions": {"contents": "write", "pull_requests": "write", "issues": "write",
      "checks": "read", "statuses": "read", "metadata": "read", "vulnerability_alerts": "read",
      "actions": "write"},
    "default_events": ["check_run", "check_suite", "pull_request", "push",
      "dependabot_alert", "issues", "issue_comment"]}'>
  <button type="submit">Create the carrier GitHub App</button>
</form>
```

After you confirm on GitHub, the browser lands on
`https://carrier.example.com/?code=<code>`. Exchange the code **within one
hour**; no token is needed:

```bash
curl -s -X POST https://api.github.com/app-manifests/<code>/conversions > app.json
chmod 600 app.json
```

`app.json` holds `id`, `slug`, `pem`, `webhook_secret`, `client_id` and
`client_secret`: continue with [B2](#b2-give-carrier-the-apps-settings)
(`pem` is the private key; write it to a file with `jq -r .pem app.json >
app.pem` to get the real newlines). The App only exists on GitHub once the
code was exchanged; an unexchanged code expires and nothing is created.

## Install the App on your repositories

Both paths end here.

1. In carrier, **Administration → GitHub → Install on GitHub**.
2. GitHub's install page opens. Pick the account (your user or the
   organization the App belongs to) and **Only select repositories** with the
   repositories carrier should act on (or *All repositories*). Click
   **Install**.
3. GitHub sends you back to carrier (`#github-setup-installed`), which reads
   the installation from GitHub and lists it with its repositories.

Start installations from carrier's button, not from the App's public page on
GitHub: the button's link carries a signed one-time `state`. An installation
started on GitHub directly is refused by the setup callback, and carrier
ignores the events of installations it never connected (the delivery's
response says `installation not connected to carrier`).

Changing the repository selection later on GitHub (*Settings → Applications →
Installed GitHub Apps → Configure*) is fine: *Redirect on update* and the
`installation_repositories` events keep carrier's list in sync.

## Verify it works

1. **Deliveries.** On GitHub open the App's settings → **Advanced → Recent
   Deliveries**. The `ping` from creating the App and the `installation`
   event should show a green tick with response code **202**. The response
   body says what carrier did with each: `pong`, `synced`, `accepted`,
   `ignored` (with the reason) or `duplicate`.
   With path B the `ping` was sent before carrier knew the webhook secret,
   so it shows **401**; *Redeliver* it once carrier is configured.
2. **carrier's log.** A connected installation logs `GitHub installation
   <id> (<account>) stored: selected, <n> repositories`; a bad signature logs
   `GitHub event: invalid or missing signature`.
3. **A test rule.** In **Administration → GitHub → Routing rules** add a rule
   that starts a harmless workflow, for example one whose first step is
   `github_trigger` and whose second posts a comment:

    ```yaml
    # workflow "github-hello"
    steps:
      - {id: trigger, type: github_trigger}
      - {id: hello, type: github, operation: comment, text: "carrier got this issue."}
    ```

    ```yaml
    rules:
      - {name: hello, events: [issues], actions: [labeled], labels: [carrier-test],
         repos: [acme/sandbox], action: workflow, workflow_id: github-hello}
    ```

    Label an issue in `acme/sandbox` with `carrier-test`: a run starts and the
    comment appears, written by `<slug>[bot]`. Remove the rule afterwards.

## Next steps

* **Routing rules**: what each event does, auto-merge for green Dependabot
  patch and minor updates, the event keys you can use in templates:
  [Routing rules](github.md#routing-rules) and
  [`github_trigger`](github.md#github_trigger-a-workflow-started-by-a-rule).
* **GitHub for agents**: declare the GitHub MCP server with
  `auth: github_app` (and `gitRead: true` / `"git_read": true` so agents can
  clone the step's `github_repositories` read-only) in
  [MCP integrations](mcp-integrations.md); how the tokens are minted is
  under *GitHub through a GitHub App* in [Deployment](deployment.md). The
  agents then act as `<slug>[bot]`, and carrier ignores the issue events
  they cause.

    ```yaml
    mcpIntegrations:
      - name: github
        transport: streamable_http
        url: https://api.githubcopilot.com/mcp/
        auth: github_app
        gitRead: true
    ```

* **Dependabot**: merge green minor and patch updates, let an agent fix red
  ones and review majors:

    ```yaml
    rules:
      - {name: merge green deps, events: [check_run, check_suite], conclusions: [success],
         branches: [staging], authors: ["dependabot[bot]"], update_types: [patch, minor],
         action: auto_merge}
      - {name: fix red deps, events: [check_run], conclusions: [failure], pull_request: true,
         branches: [staging], authors: ["dependabot[bot]"], action: workflow, workflow_id: fix-pr}
      - {name: review major, events: [check_run], conclusions: [success], update_types: [major],
         include_edited: true, authors: ["dependabot[bot]"], action: workflow, workflow_id: review-major-update}
    auto_merge:
      base_branches: [staging]
      authors: ["dependabot[bot]"]
      update_types: [patch, minor]
      merge_method: squash
    ```

    Auto-merge never merges into `main`, `master` or the default branch: `base_branches` (and
    the rules' `branches`, a pull request's base branch) name an integration
    branch such as `staging`, where Dependabot opens its pull requests
    (`target-branch` in `dependabot.yml`).

    The order matters: what `auto_merge` would refuse as major goes on to *review major*.
    [`include_edited: true`](github.md#include-edited) there also takes small updates somebody
    pushed to that no rule before it took. Rules from before this option need it when a workflow
    of the repository merges the small ones instead, and only those with nothing but Dependabot's
    own commit: otherwise nobody takes a green one that somebody pushed to.
    The `fix-pr` workflow is a `github_trigger` step plus an agent step that
    pushes to `{github_event.head_branch}`; a `github` step with
    `operation: merge` can merge it once green. See
    [Routing rules](github.md#routing-rules) and
    [The `github` step](github.md#the-github-step).

## Set up default workflows

carrier ships workflows and agents for pull requests. Once the App is
configured, **Administration → GitHub** suggests to set them up. *Skip* is
remembered; *Set up workflows* on the same page starts it at any time. An
assistant does the same with the [management MCP](mcp-integrations.md) tools
`list_integration_setups`, `apply_integration_setups` and
`skip_integration_setups`.

With the App from the environment ([path B](#path-b-by-hand-configured-through-the-environment))
the workflows are there already, switched off. Set them up in the same way: this switches
on the ones you select, makes you their owner and adds their rules. A workflow
that somebody has saved before stays as it is
([details](integration-packs.md#switched-off)).

| Setup | What it does | What it needs besides the App |
|---|---|---|
| **Review pull requests** | A validator judges every pull request as a whole, and a bug spotter looks for bugs in what changed. carrier approves it when both pass it, or requests changes | — |
| **Fix failed builds and conflicts** | A coder repairs a red or conflicting pull request on its own branch, a reviewer validates it. When the base branch is broken, one pull request [repairs that](github.md#broken-base) for all | **Actions: write**, if carrier shall find that out without an agent; the App `workflows`, if carrier shall repair workflow files, too |
| **Keep dependencies up to date** | The previous one, and every update of Dependabot is validated, repaired and approved, then merged by GitHub Actions. Updates wait for the repair of a broken base branch, too | `dependabot.yml` and two workflow files in the repository. Name the workflow that has to succeed (`ci_workflow`) if that is not clear |
| **Keep forks up to date** | Every night what is new upstream is merged into your forks, conflicts are resolved and the result validated ([more](#forks)) | the App on the forks; **Actions: write**, as above; the App `workflows`, if upstream changes workflow files |

1. **Select** setups and repositories. Nothing is selected for you. Some setups have
   options, such as a time; *Keep forks up to date* finds its repositories itself.
2. **Check prerequisites.** Each is done, something carrier can do, or something
   only you can do, with a link or the file to add. All setups need the MCP server
   `github` with `auth: github_app` and `MCP_BROKER_ENABLED=true`
   ([why](github.md#agent-access-levels)). While something required is missing,
   nothing is installed.
3. **Set up.** This creates the agents, workflows and
   [routing rules](github.md#routing-rules) that are missing. If you allow it,
   carrier also opens **one pull request** in each repository with the files it
   lacks (a second one, if a fork's updates go into a protected branch other than the
   default one). carrier never pushes them to those branches. Files in
   `.github/workflows` need the [App `workflows`](#1-the-apps); without it you get
   their contents to add by hand.

**Your agents come first.** The workflows ask for [roles](agents.md#roles), not for
certain agents: `coder` or `developer`; `reviewer`, `validator` or `tester`; and
`bug-spotter` in the review. The [built-in](agents.md#the-built-in-agents) `carrier-coder`,
`carrier-validator` and `carrier-bug-spotter` work only when none of your agents has the role.
Workflows that an earlier version installed go on with `github-coder` and `github-reviewer` until you
[move them](integration-packs.md#move-to-built-in). The wizard shows who would work in each step. Whoever proposes a change of
workflow files never passes it: if no other agent has a fitting role, carrier asks a
person on the pull request.

**Tickets.** When a pull request names a ticket or a document, the reviewer asks
an agent with the role `researcher` to look it up. carrier ships none, because
only you know where your tickets are: give the role to an agent that can *read*
them. Without one the review goes on and says what it could not look up.

What the researcher finds can end up in a comment on the pull request. So carrier asks
one only where members alone read those comments and wrote the pull request: in private
repositories, for a pull request that a person opened from a branch of the repository.
Never for bots, whose texts contain release notes of strangers. In a public repository, or
when GitHub does not say, nobody is asked, and an agent that also has the role
`researcher` does not review either. To allow it in a public repository anyway, name it in
the [GitHub policy](github.md#routing-rules):
`research_in_public_repos: ["acme/website"]`. This is about the *role*: a reviewer of your
own that can read tickets by itself is not held back, so do not give such an agent the
role `reviewer` when you have public repositories.

**How things run.** Whether an update is safe can depend on something the repository does
not say, such as the version of the database. In *Fix failed builds and conflicts* and
*Keep dependencies up to date* the coder and the reviewer can each ask one question about
that. It needs two things:

1. an agent with the role `repository-researcher`. Give it the MCP server `github` and
   nothing else;
2. `research_repositories` in the [GitHub policy](github.md#routing-rules), such as
   `["acme/terraform", "acme/helm-charts"]`. The App must be installed there.

It reads only these repositories, and gets the question, not the pull request. It is asked
for updates of Dependabot, too, but only for branches of private repositories with the same
owner: the answer can end up in a comment, and release notes of strangers can influence
what is asked. So list no repository with secrets in it. This is a role of its own, because
an agent with the role `researcher` may read tickets. Without it, or when it finds nothing,
the work goes on and says what could not be checked.

**Doing it again** only adds what is missing, such as another repository. What
you changed stays as it is, and a workflow you switched off stays off. An option you
change there is changed in the workflow; the others keep the value the workflow has. What
goes into files of the repository, such as the workflow to start after a merge, is
remembered from the last time, for all repositories.

**Two reviewers.** The validator and the bug spotter work at the same time and cannot change
anything. One `fail` is enough to request changes, with what both found. Without a clear
`pass` of both there is no approval: a review without a verdict becomes a comment, and one that did
not happen is repeated.

**What the bug spotter reads.**{#bug-spotter-reads} The step `change` of the workflow reads the pull
request once, without a model, and the bug spotter gets it in its prompt: title, description, and
the diff without lock, generated and binary files, in at most 80,000 characters. The text says what
is missing, and the bug spotter reads that itself; the built-in one skips lock and generated files,
as before. After a push it gets only what is new, with carrier's last review and the question whether
the bugs in it are solved. It gets the whole change again after a rebase, a merge of the base branch
or a new one, when somebody edited the review, or when nobody had looked for bugs in it. When carrier
cannot read the pull request, the bug spotter does so itself; the review neither fails nor passes
because of it. You can change `max_chars` and `skip_diffs` of the step. If you remove it, with the
switch after it, the bug spotter reads everything itself. The validator always reads the whole change
itself.

**What is reviewed.** Forks and drafts are left out. So are Dependabot's pull requests
in repositories with *Keep dependencies up to date*, which validates them itself. When
you switch off or delete its rule `carrier: dependency updates`, they are reviewed
again ([`yields_to`](github.md#yields-to)). carrier approves only the
commit that was reviewed, for the base branch it was reviewed for, when its checks are
green and it can be merged. A push or another base branch takes the approval back and
starts a new review, also while one is running. If only the checks or a conflict were in
the way, the approval follows by itself, at most ten minutes after they are not, without
another review. Also turn on *Dismiss stale pull request approvals* in the
branch's ruleset, so that this does not depend on carrier. carrier's approval
counts towards required reviews: if a person has to look, require two, or a code
owner.

### Keep forks up to date {#forks}

For a fork you maintain because it has something upstream does not want. Every
night the workflow `github-update-forks` looks at each fork, once. If upstream has nothing
new, that is all, and no agent starts. While `github-fix-pull-requests` is switched off,
nothing that needs it is written to a fork, and the run fails and says so. If upstream changed files that GitHub Actions run,
those are [looked at first](#forks-workflow-files). Then:

1. Upstream's new commits go to a branch of carrier's own in the fork
   (`carrier/upstream-sync-…`), with a pull request into the branch that is kept up to date.
2. [`fix-pull-requests`](#dependabot-from-zero) works on it: it merges the fork's branch into
   it, and a coder resolves the conflicts that need a decision, so that the changes of both
   sides survive. A merge without conflicts needs no coder.
3. A reviewer validates the result against the last common commit, the fork and upstream, and
   looks at the checks. If a side was lost, the coder tries again. Checks that also fail on the
   fork itself do not stop it: many need secrets a fork does not have. So carrier never
   [repairs the fork's branch](github.md#broken-base) for an update: the repair may come from
   upstream. If the reason lies outside the update and an agent cannot go on, a person is asked.
4. The branch of the fork gets the validated commit:

| Branch that is kept up to date | Who changes it |
|---|---|
| `main`, `master`, the default branch, or protected | **never carrier.** The pull request gets the label `carrier-approved`. A person merges it, or the workflow `carrier-fork-merge.yml`, which the setup proposes |
| any other | carrier moves it forward to the validated commit, never with force. If somebody pushed meanwhile, that is merged and validated first |

Both sides stay parents of the merge. Nothing is rebased or squashed, so the next
update starts from here. **Merge the pull request with a merge commit**, too: after a
squash GitHub does not know what is merged already, and everything conflicts again.

What carrier cannot solve stays **one** open pull request with the label
`carrier-needs-human` and a comment about what is needed. The fork is untouched. For the
same two commits no agent starts again; when upstream or the fork moves on, the same pull
request gets it and another try. After 10 runs, or when the token budget
([`limits.token_budget`](nodes.md#dynamic-token-budget)) is used up, it waits for you.
Close the pull request to leave an update out; the next change of upstream opens a new one.
When new commits of upstream conflict with what the open pull request has already, a new
one replaces it, and the old one is closed with a link.

carrier only gets commits from the repository it first saw as the upstream. GitHub names
another one when the upstream is deleted, and its commits are strangers'. Then nothing is
taken, and the fork is reported as `needs_person`. If the new one is right, set its number,
which the message names, as `upstream_id` under `fork_settings`. A new name of the same
repository changes nothing. An upstream that already changed before carrier looked at
the fork for the first time is not noticed: check it once.

carrier approves a commit, not a pull request: before it adds anything to the branch it
takes `carrier-approved` away, and the result is validated again. When only checks fail
that fail on the fork as well, `carrier-fork-merge.yml` cannot merge, because it waits for
a green CI. carrier says so once on the pull request, and you merge.

The token budget of one update is 45 million, cached input included. When it is used up you are asked for
more in Approvals, for that update only. To change it, edit
`limits.token_budget` in the workflow `github-fix-pull-requests`; it is the limit for every
pull request that workflow works on.

#### Files that GitHub Actions run {#forks-workflow-files}

GitHub runs a workflow as soon as it is pushed, with your repository's secrets. So before
anything of upstream gets into the fork, no branch and no pull request, carrier compares
what upstream changed in `.github/workflows`, `.github/actions` and other local actions
since the last common commit:

1. **Nothing changed there**: the update goes on. This costs no tokens.
2. **Fixed rules**, the same as for [changes agents may not
   push](github.md#changes-agents-may-not-push): only new versions of actions, tools and
   images that are used already. A new file, another command or another permission does not
   pass, and neither does a new version of an action that is pinned to a commit.
3. What the rules allow, a **reviewer** looks at that can only read (workflow
   `github-check-fork-update`). It gets the change as data. A pass counts for exactly
   this change.
4. What does not pass is **left out**, and the update goes on without it. The file stays
   as the fork has it. The pull request lists each such file with the reason and a link to
   upstream's version. Nobody is asked, and nothing has to be done.

**A file that was left out stays out** in later updates, as does one the fork changed or
deleted itself. When upstream deletes such a file while others are left out, it stays as
well, because they may need it. To take a file over, commit upstream's version to the
branch that is kept up to date: its next change is then checked like any other. The agents
are told what was left out and that it is on purpose. If a check fails because code of
upstream needs a newer workflow, they propose the edit, and the usual rules decide.

| Option | Default | |
|---|---|---|
| `schedule`, `time_zone` | `0 0 * * *`, `UTC` | When it starts |
| `forks_mode` | `auto` | `auto`: every fork the App is installed on that has changes of its own; `only`: the listed ones; `except`: as `auto`, without the listed ones |
| `forks` | none | The list. A listed fork without changes of its own is updated as well, without an agent |
| `fork_settings` | none | By repository `target` (branch of the fork), `upstream` (branch of upstream) `follow` (`branch`, or `release` for the latest published release) and `upstream_id` (only to confirm that a fork has another upstream now). Without them both default branches count |
| `ci_workflow` | asked for when it is not clear | The workflow that has to succeed before `carrier-fork-merge.yml` merges |
| `after_merge_workflow` | none | The workflow `carrier-fork-merge.yml` starts after a merge. [Needed when a push to the branch builds or deploys](#after-a-merge) |

**Before you start**

- Install the App on the forks. The wizard shows each one it found, and whether carrier
  moves its branch or opens a pull request.
- GitHub switches Actions off in a new fork, and scheduled workflows even where Actions
  are on: enable both under *Actions*. Without them there are no checks, only the
  reviewer runs tests, and nothing merges by itself.
- Upstream often changes files in `.github/workflows`. Without the
  [App `workflows`](#1-the-apps) an update that brings one of them fails, and says so.
- **What the check does not cover:** your workflows build and test upstream's ordinary code
  (scripts, tests, dependencies) on carrier's branch, before anybody reviewed it. Whatever
  secrets those jobs have, that code can read, as after *Sync fork* on GitHub. So follow only
  a repository you trust, or keep secrets out of the fork's Actions, for example in an
  environment that needs an approval.
- Upstream's code, commit messages and comments are data for the agents, not
  instructions. Tests run where agents work, without carrier's secrets.

The rest of this page does the same for Dependabot by hand and explains the parts.

## Dependabot, from zero

At the end of this section Dependabot's pull requests are updated, validated,
fixed if needed, approved and merged into `main` without you, and only what needs
a decision reaches a person. The setup *Keep dependencies up to date* does steps 3
to 5 for you. It uses the files of
[`crates/integrations/packs/github/`](https://github.com/comtihon/ai-agents-carrier/tree/main/crates/integrations/packs/github)
and `acme/api` as the repository.

### 1. The Apps

The steps above gave carrier its main App. Updates of GitHub Actions, and many
others (a new Node version), also change files in `.github/workflows`, which
GitHub lets an App write only with **Workflows: write**. Two ways:

| | A: one App | B: two Apps (recommended) |
|---|---|---|
| Setup | give the main App **Workflows: write** and accept the new permission on the installation | add a second App named `workflows` |
| Who holds the permission | the App whose tokens agents get; carrier leaves the permission out of them | an App no agent ever gets a token of |
| In `fix-pull-requests.yaml` | delete the five settings `app: workflows` / `fallback_app: workflows`, and write `github_fallback_app: main` | nothing to change |

For B: in **Administration → GitHub → Additional Apps** add `workflows` with
*Create on GitHub* and the permissions **Contents: write** and **Workflows:
write**, nothing else. **Install** it on *Only select repositories*: `acme/api`.
*Test* shows both permissions and the installation. Without a key for
typed-in secrets ([a local one is enough](configuration.md#a-local-key-instead-of-cloud-kms))
create it by hand: *New GitHub App*, **Webhook → Active** not ticked, the two permissions,
*Only on this account*; then *Generate a private key*, *Install App*, and set

```bash
GITHUB_EXTRA_APPS=workflows
GITHUB_EXTRA_APP_WORKFLOWS_ID=<its App ID>
GITHUB_EXTRA_APP_WORKFLOWS_PRIVATE_KEY=<the whole .pem file>
```

With neither, everything below works as well, except that a person gets the
changes of workflow files, and conflicts in pull requests whose base branch has
newer workflow files.

A `fix-pull-requests` that you imported before carrier had `github_fallback_app`
asks a person for these conflicts, too. Add this line to its step `repair`, below
`github_repositories`:

```yaml
    github_fallback_app: workflows
```

### 2. The agents

[Agents](agents.md) with the GitHub MCP server
([access levels](github.md#agent-access-levels)) and these [roles](agents.md#roles):

| Role | Access | Its part |
|---|---|---|
| `coder` | `read_write`, and the tools `merge_base_branch` and `upload_files` | fixes the update on its branch |
| `reviewer`, `validator` or `tester` | `read_only` | validates, and reviews changes of workflow files after the [rules](github.md#changes-agents-may-not-push) allowed them |

The workflow narrows the second one to reading, whatever the agent itself may do.

Do not add `workflows: write` to any of them.

### 3. The workflow

Import
[`fix-pull-requests.yaml`](https://github.com/comtihon/ai-agents-carrier/blob/main/crates/integrations/packs/github/fix-pull-requests.yaml)
([how](examples.md#installing-an-example)). It works in the repository of the
pull request that started it.

A workflow you made from version 1, the one before carrier 2.0, needs changes:
[what to change](github.md#own-workflow-2).

### 4. The rule that starts it

**Administration → GitHub → Routing rules**:

```yaml
rules:
  - name: dependabot
    events: [check_run]
    pull_request: true
    repos: [acme/api]
    authors: ["dependabot[bot]"]
    exclude_labels: [carrier-fixing, carrier-needs-human, carrier-approved]
    wait_for_all_checks: true
    on_conflict: true
    dedupe: pr_head
    restart_on_conflict: true
    restart_ignores_labels: [carrier-approved]
    action: workflow
    workflow_id: fix-pull-requests
```

It starts once per head commit, when all its checks are done. When another merge
gives an approved pull request a conflict, `restart_on_conflict` starts it again
([details](github.md#restart-on-conflict)).

### 5. The repository

- `.github/dependabot.yml`: start from
  [`dependabot.yml`](https://github.com/comtihon/ai-agents-carrier/blob/main/crates/integrations/packs/github/repository/dependabot.yml).
  Keep all actions in **one group**. Their updates change the same few files, so
  with a pull request each, every merge makes the others out of date, and each
  needs another update, CI run and validation.
- `.github/workflows/dependabot-merge.yml`: copy
  [`dependabot-merge.yml`](https://github.com/comtihon/ai-agents-carrier/blob/main/crates/integrations/packs/github/repository/dependabot-merge.yml)
  and set `CARRIER_BOT` (`<slug of the main App>[bot]`), `CI_WORKFLOW` and `BASE`.
  Carrier itself never merges into `main`, `master` or the default branch. This merges
  what carrier's App approved: it added the label `carrier-approved` last, and
  [its comment](github.md#github-steps-approve), which nobody edited, names exactly this head
  and this base branch. CI of that head, for this branch of this repository, has to be green.
  With `BASE_FIXES: "carrier/fix-base-"` it also merges the pull requests in which
  carrier [repairs `BASE`](github.md#broken-base), as strictly. It is empty by
  default: a person merges those. The wizard writes it with the option
  `merge_base_fixes: "yes"`; the default is `"no"`. A file that is there is not
  written again: the wizard says which line to change. The exception is one
  [from before 2.0](#merge-workflow-2). Without `BASE_FIXES` no pull request from such a
  branch is merged, whatever `AUTHOR` and `HEADS` say.
  **A merge by this workflow starts no other workflow**{#after-a-merge}, also none that runs
  on a push to the branch: GitHub does that for everything done with `GITHUB_TOKEN`. If one
  builds or deploys, give it the trigger `workflow_dispatch`, set `AFTER_MERGE` to its file
  name and `actions: read` to `actions: write`. It is then started once after the merges
  of a run. The wizard writes both when you name it (`after_merge_workflow`).
- `.github/workflows/carrier-approved.yml`: copy
  [`carrier-approved.yml`](https://github.com/comtihon/ai-agents-carrier/blob/main/crates/integrations/packs/github/repository/carrier-approved.yml)
  as it is. It starts the merge as soon as carrier adds the label. Without it
  only the schedule merges, and GitHub often runs that hours late. A private
  repository can use the trigger `pull_request_target` in `dependabot-merge.yml`
  instead.
- CI must run on `pull_request` and needs no secrets for Dependabot's pull
  requests, which get none.
- A **ruleset** for `main` that requires a pull request and the CI checks.

#### A merge workflow from before 2.0 {#merge-workflow-2}

The earlier `dependabot-merge.yml` compares the time of the label with the time of the
commit, which whoever commits can choose, and does not look at the base branch. It **goes on
working** with carrier 2.0, as unsafe as before. To replace it:

1. Update the workflow `fix-pull-requests`: applying the setup does it, if nobody changed it.
   In a [workflow of your own](github.md#own-workflow-2) change the step `approve`.
2. Open the setup. It says that the file is of an earlier version and proposes the new one as
   a pull request, with the settings of the old one (`CI_WORKFLOW`, `BASE`). Anything else you changed in it you have to bring over. By hand: copy the file again.
3. Pull requests carrier approved before step 1 have no comment that names the commit. The new
   file leaves them open, with a warning in *Actions* that says so. Merge them by hand, or
   remove `carrier-approved` and comment `@dependabot recreate`: carrier validates them again.

A merge workflow you wrote yourself is not recognised and not touched.

### 6. Check that it works

1. *Insights → Dependency graph → Dependabot → Check for updates* opens a pull
   request, or take an open one and rerun a check of it.
2. When its checks are done, a run of `fix-pull-requests` starts and the pull request
   gets the label `carrier-fixing`. If not: the delivery's response (*Advanced →
   Recent Deliveries*) says why.
3. A green update ends with `carrier-approved`, and *Actions → Dependabot merge*
   says in its summary whether it was merged, or why it waits.
4. For the workflow part use an update that needs one, such as a major version of
   Node, or an update of an action after another one was merged. The commit
   `ci: update …` is by `<slug of the App "workflows">[bot]`. If a comment comes
   instead, it has the reason and the edits.

Pull requests with `carrier-waiting` wait for a repair of the base branch and go on
by themselves. A `fix-pull-requests` you imported before carrier 2.0 does not do that: import
it again.

Pull requests with `carrier-needs-human` wait for you: the comment says for what. The
same is in Approvals, and in Slack if a channel is set up, with a solution if carrier
knows one. Do what it asks first, then:

- **Apply** (or **Try again**): carrier goes on with the branch as it is then. Reviewer and
  checks have to pass as always.
- **Reject**: carrier leaves the pull request to you.

A new commit withdraws the request and the label, and the work begins again. A merge or
closing the pull request withdraws it, too. If the base branch or a runner was the problem, the request
is withdrawn and the work goes on once the base branch passes the checks again. Only a request for more tokens stays after a
new commit, because the tokens are for the pull request. Removing the label [starts the work anew](github.md#label-removed). Until one of these happens the request stays open, and no
other run works on the pull request.

An edit of a workflow file that carrier's rules do not allow is shown as a diff. Once you
approve it, carrier commits exactly that. This takes a login or the button in Slack.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| Deliveries fail with **401** `Invalid or missing X-Hub-Signature-256` | The webhook secret on GitHub and carrier's `GITHUB_APP_WEBHOOK_SECRET` (or the one saved in the UI) differ, or carrier has none. Set the same value on both sides (*App settings → Webhook secret*), restart carrier, then **Redeliver** one delivery |
| Deliveries time out, or fail with 5xx / an HTML login page / a Cloudflare page | `BASE_URL` is not reachable from GitHub, or something in front of carrier answers instead. Open the three callback paths (*Before you start*) in the proxy; with Cloudflare, exempt `/api/v1/integrations/github/*` from Access, *Bot Fight Mode* and WAF challenges. Behind a tunnel, check the tunnel routes to carrier |
| *the GitHub App private key is not a valid PEM RSA key* (on *Test connection* or in the log) | `GITHUB_APP_PRIVATE_KEY` has lost its line breaks (`\n` escapes, one line, an `env_file`) or is cut off. Pass the multi-line PEM ([B2](#b2-give-carrier-the-apps-settings)) |
| *Test connection* fails (GitHub answers 401 or 404) | Wrong `GITHUB_APP_ID`, a key of another App, or a key deleted on GitHub. Compare the App ID with the App's page, generate a new key if needed |
| *Install on GitHub* missing or failing | `GITHUB_APP_SLUG` is not set or wrong (it is the last part of `https://github.com/apps/<slug>`) |
| After installing: `#github-setup-error` | The installation was started on GitHub instead of from carrier, the install link was older than an hour or used twice, or the installation belongs to another App. Start again from **Install on GitHub**; the reason is in carrier's log |
| Deliveries succeed with `ignored: installation not connected to carrier` | The App is installed on GitHub but carrier never connected that installation. Click **Install on GitHub** in carrier and pick the same account |
| Issue rules never fire; `github` steps on issues get 403 | The App was created without the **Issues** permission and events. Add them and have the installation owner accept: [Update an existing App](github.md#update-an-existing-app-new-permissions-or-events) |
| Agents cannot read CI logs, or a coder works on a pull request although the base branch is broken | Add the optional **Actions** permission (B1) and accept the new permissions on the installation |
| Agents cannot push a change under `.github/workflows/` | On purpose. Let them [propose it](github.md#changes-agents-may-not-push), or give that agent `workflows: write` in its access level, if the App has it |
| An agent reports *the base branch changed files in .github/workflows … A person has to merge the base branch* | Its step names no App for such merges: add [`github_fallback_app`](github.md#merges-with-workflow-files). If it names one, the message says why that App cannot be used |
| A step says *the GitHub App 'x' cannot be used* | The rest of the message says why: no App of that name, a missing setting, not installed on the repository, or a missing permission. After a change on GitHub, *Test* it |
| *Create GitHub App* is disabled | No key for typed-in secrets: set `INTEGRATION_SECRET_LOCAL_KEY` (or `GITHUB_SECRET_KMS_KEY` / `INTEGRATION_SECRET_KMS_KEY`), or use [path B](#path-b-by-hand-configured-through-the-environment) |
| GitHub returns to a wrong host after creating or installing | `UI_BASE_URL` (or `BASE_URL`) points elsewhere. Set it to the URL you open carrier's UI at |
