# Definition repositories

A **definition repository** is a git repository (or a folder inside one) that
holds agent, workflow, script, runtime pool and runner definitions as YAML files.
Super admins connect any number of them; carrier keeps its definitions in step
with each repository, the way Argo CD keeps a cluster in step with git. Use it
to share agents and workflows between teams or carrier instances, or as a
marketplace of ready-made ones.

## Repository settings

| Field | Meaning |
|---|---|
| `id` | Stable slug (`[a-z0-9-]`, ≤ 40), chosen on creation. |
| `name` | Display name. |
| `url` | `https://host/path.git`, `ssh://git@host/path.git` or `git@host:path.git`. No other scheme (`file://`, `git://`, `ext::` …) is accepted. |
| `ref` | Branch to follow (default `main`). Tags and SHAs are accepted for read-only repositories. |
| `path` | Folder inside the repository that holds the definitions (default: the root). Relative, no `..`. |
| `mode` | `read_only` (default): items from the repository cannot be changed in carrier (duplicate one to customise it). `read_write`: an edit or delete of an agent or workflow in carrier is committed and pushed to the repository first; carrier is only changed once the push succeeds. `backup` and `both`: see [Backup and two-way repositories](#backup-and-two-way-repositories). |
| `source_of_truth` | The same choice in other words, instead of `mode`: `git` (`read_only`), `carrier` (`backup`) or `both`. |
| `visibility` | `public`, `team` or `private`: what every item from this repository becomes. `team` needs `team_id`; `private` belongs to `owner_id` (default: the admin who adds the repository). Whatever a file says about visibility is ignored. |
| `trusted` | Off by default. See [Trust](#trust). |
| `prune` | On by default: an item whose file disappears from the repository is deleted from carrier (a runner is revoked). Off: it is detached instead and stays as an ordinary item. |
| `enabled` | Off: no syncing, items stay as they are. |
| `poll_interval_s` | How often carrier fetches the repository (60 – 86400, default 300). A webhook makes it fetch at once. |
| `auth` | `{"kind": "none"}`, `{"kind": "token", "username", "token": <secret>}` (HTTPS; `username` defaults to `x-access-token`, which GitHub accepts; GitLab wants `oauth2`), `{"kind": "ssh", "private_key": <secret>, "known_hosts": "<line(s)>"}` or `{"kind": "github_app"}`, see [GitHub App](#github-app). |

A secret (`token`, `private_key`) is given as `{"value": "…"}` (encrypted
before it is stored, needs `INTEGRATION_SECRET_KMS_KEY`,
`DATASOURCE_SECRET_KMS_KEY` or `INTEGRATION_SECRET_LOCAL_KEY`), `{"secret_ref": "…"}` (a Secret Manager
reference) or `{"from_config": "ENV_NAME"}` (a backend config value). A
reference must be bound to the repository's host in `SECRET_HOST_BINDINGS`. A
secret is never returned by the API, written to logs, put on a command line or
into a URL, and the management MCP tools never take one: set credentials in the
UI or with the REST API.

SSH needs `known_hosts`: carrier checks the server's host key strictly and
never trusts a key on first use.

### GitHub App

`{"kind": "github_app"}` reaches a repository on GitHub as the App of the
[GitHub integration](github.md). Prefer it to a token or a deploy key: no secret is
entered or stored for the repository. For each sync carrier uses an installation token that ends
after at most an hour and reaches the files of this one repository only: `contents: read`, or
`contents: write` when carrier also writes to it.

The App needs the permission *Contents* (*Read and write* for a repository that carrier writes to),
and its installation has to include the repository. The URL must be the `https://` one on the GitHub
the App belongs to; the App's tokens are sent nowhere else.

## Files

```
<path>/
  agents/*.yaml      # one agent per file
  workflows/*.yaml   # one workflow per file
  scripts/*.yaml     # one library script per file
  pools/*.yaml       # runtime pools
  runners/*.yaml     # machines allowed to join as runners
```

`.yaml`, `.yml` and `.json` files are read; anything else is ignored. Limits:
500 files, 256 KiB per file, 8 MiB in all; symbolic links are not followed.

* **Agents and workflows** are the same documents the REST API takes, with an
  `id`. Visibility, owner, grants and the server-set fields (`builtin`,
  `integration`, `managed_by`, …) in a file are ignored. An agent with
  `default_runtime: runner` may name a runner of the same repository with
  `runner: <runner name>` instead of `runner_id`.
* **Scripts**: `{id, name, description, code}`. They need a trusted repository.
* **Pools**: `{id, name, description, members: [agent ids]}`. Members must be
  runner agents of the same repository.
* **Runners**: `{name, device_key: <public P-256 JWK>, labels, agent_concurrency}`
  (or `device_key_thumbprint` instead of the key). See [Runners](#runners).

An id already taken by an item that is not from this repository is not
overwritten: the file is reported as a conflict. So is a new agent with the id of
a [built-in one](agents.md#the-built-in-agents).

## Sync

Every `poll_interval_s` (a system schedule, run by one replica), on a webhook
call, or on *Sync now*, carrier fetches the branch (shallow, no tags, no
submodules, no hooks), parses every file and then, per item:

* creates it, or updates it when the file changed (a new workflow is **off**
  unless its file says `enabled: true`, so shared cron and webhook triggers do
  not start firing on their own);
* stamps it with `source: {repo_id, repo_name, path, commit, mode}`;
* deletes (or, with `prune` off, detaches) items of this repository whose file
  is gone.

Carrier-local state is kept across syncs and never written back: whether a
workflow is on, `max_concurrency` of agents and workflows, grants, and a workflow's canvas
layout (`ui`) unless another change is written with it.

A file that does not parse or validate is skipped and reported; the rest of
the repository still syncs, and the item from the last good version stays.
The repository's `status` holds the last commit, time, counts and every
problem (`[{path, error}]`).

### Webhook

`POST /api/v1/webhooks/definition-repos/{repo_id}` with the repository's webhook
secret, which carrier generates and shows once (on creation and on rotation):

* GitHub / Gitea / Forgejo: `X-Hub-Signature-256: sha256=<HMAC of the body>`;
* GitLab: `X-Gitlab-Token: <secret>`;
* Bitbucket: `X-Hub-Signature: sha256=<HMAC of the body>`.

The secret is stored as KMS ciphertext when a KMS key is configured, otherwise
derived from `WEBHOOK_SECRET` (HMAC with a per-repository nonce). With neither,
the repository has no webhook and is only polled.

The body is never trusted: a valid call only makes carrier fetch the repository
itself, at most once every 10 seconds per repository.

## Read-write repositories

When a user saves (or deletes) an agent or workflow that came from a
`read_write` repository, carrier

1. checks the user may edit the item (the ordinary rules: owner, team, grants);
2. fetches the branch and checks the file is still the version carrier last
   synced; otherwise refuses with **409** (*sync the repository and edit again*);
3. writes the file (YAML; comments in the old file are lost), commits it as
   `carrier: update workflow <id>` with the user's display name as author and
   a `Carrier-User: <user id>` trailer, and pushes to `ref`;
4. saves the item with the new commit.

A refused push (protected branch, no write access) leaves carrier unchanged and
reports the git host's error (**502**). Creating new items in a repository from
carrier is not supported; add the file in git. Pools and runners from a
repository are read-only in both modes.

## Backup and two-way repositories

A `backup` repository takes every change from carrier; a `both` repository
also brings changes made in git back. Both need a branch as `ref` and the
visibility `public` (the items of everybody and of every team) or `team` (the
items of that team).

* **What is exported**: agents, workflows and library scripts, also ones that
  were made in carrier. Not private items, not what comes with carrier or an
  integration, and not what belongs to another repository.
* **When**: after each change, whether it came over the REST API, MCP or a
  chat, as a commit with the display name of its author. Deletions too.
* **A save never waits for git.** While the repository cannot be reached the
  change is pending; carrier tries again with each poll, also after a restart.
* **Credentials are never exported.** Definitions name their secrets. An item
  that seems to hold a credential itself is not exported and is listed in
  `status.blocked`.
* **More than 10 deletions** in one sync, in either direction, wait in
  `status.held_deletions` until an admin confirms them.
* **`backup`: a change made in git is replaced** by carrier's version, with a
  warning in `status.warnings`.
* **`both`: an item changed on both sides is a conflict.** Neither side is
  overwritten until an admin chooses one.

**Restoring** from a `backup` repository is done by hand: a preview shows what
each file would create or replace, and only the chosen items are restored.
Workflows are restored switched off unless asked otherwise.

Every user can see how their items are backed up, with `GET
/api/v1/backup-state`: `backed_up`, `pending`, `carrier_only`, `failed` or
`conflict`.

## Trust

A repository is a supply chain: whoever can push to it changes what carrier
runs. An **untrusted** repository (the default) may not bring anything that
executes code or widens access, and such items are rejected and reported:

* agents with `default_runtime` `docker` or `k8s`, an `image`, a `helm_chart`
  or `helm_values`, or `brain_access` other than `none`;
* workflows with `python` or `execute` steps, integration steps (gbrain,
  Sentry), or `brain_access` other than `none`;
* any runner.

Only a super admin can mark a repository trusted. Even a trusted repository
cannot bring integration workflows (gbrain/Sentry defaults); those come from
the integration packs.

## Runners

A runner file pre-authorises a machine by its **device key**, the P-256 key
acp-web-proxy creates on first start (`acp-web-proxy runner key` prints the
public half). It needs a trusted repository.

* A machine that already runs as a runner with that key is **adopted**: its
  name, labels, agent limits and visibility come from the file.
* A machine that enrolls (`acp-web-proxy runner enroll`) with that key is
  **approved automatically**, without the six-digit number, once it proves it
  holds the private key: its enrollment poll carries an `X-Carrier-Proof` signed
  with the device key and bound to the poll token (acp-web-proxy 0.5.8 and later). A request without a valid
  proof waits for ordinary approval.
* Removing the file revokes the runner (with `prune` on): its credential stops
  working at once.

Its id is stable (`rnr-` + a hash of the repository and the runner name), so
agents and pools in the repository can name it before the machine enrolls.

## API (super admins)

| Method | Path | |
|---|---|---|
| GET | `/api/v1/definition-repos` | list, with status |
| POST | `/api/v1/definition-repos` | create → the repository and, once, `webhook_secret` |
| GET | `/api/v1/definition-repos/{id}` | one, with status and items |
| PUT | `/api/v1/definition-repos/{id}` | change settings (secrets left out are kept) |
| DELETE | `/api/v1/definition-repos/{id}?keep_items=false` | remove; its items are deleted (or detached with `keep_items=true`) |
| POST | `/api/v1/definition-repos/{id}/sync` | sync now → the status |
| POST | `/api/v1/definition-repos/{id}/webhook-secret` | rotate → the new secret, once |
| POST | `/api/v1/definition-repos/{id}/confirm-deletions` | `{items: ["script:a", …]}`: let these held deletions happen |
| GET | `/api/v1/definition-repos/{id}/conflicts/{kind}/{item_id}` | both versions of an item in conflict |
| POST | `/api/v1/definition-repos/{id}/conflicts/{kind}/{item_id}` | `{keep: "carrier"\|"git"}` |
| GET | `/api/v1/definition-repos/{id}/restore` | what a restore from a backup would do |
| POST | `/api/v1/definition-repos/{id}/restore` | `{commit, items, enable_workflows}`: restore these; 409 when git has moved on |

A repository response: `{id, name, url, ref, path, mode, visibility, team_id,
owner_id, trusted, prune, enabled, poll_interval_s, auth: {kind, username,
token_set | private_key_set, known_hosts}, webhook_url, status: {state:
never|ok|error|syncing, commit, synced_at, error, counts: {agents, workflows,
pools, runners}, problems: [{path, error}]}, created_by, created_at}`.

Items carry `source` in every agent, workflow, pool and runner response.

Management MCP tools (super admins): `list_definition_repos`,
`get_definition_repo`, `create_definition_repo`, `update_definition_repo`,
`delete_definition_repo`, `sync_definition_repo` (no credentials).

## Security summary

* Super admins only, on every surface; items get the repository's visibility,
  never their own.
* git runs as a child process with an argument list (no shell), a fixed
  environment (no user or system git config, no prompts, no askpass), only the
  `https` and `ssh` protocols, no redirects, no hooks, no submodules, no
  symlinks, a timeout, and its own temporary directory.
* git must be 2.37 or newer for `https` (2.31 for `ssh`): older versions ignore
  the pinning to the checked address, so carrier refuses to sync with them.
* HTTPS credentials go to git through the environment (`GIT_CONFIG_*`), never
  the command line or the URL; an SSH key is written to a `0600` file in a
  private temporary directory and removed afterwards. Host keys are pinned.
* URLs resolving to loopback, link-local (cloud metadata) or private addresses
  are refused unless the host is listed in `DEFINITION_REPO_PRIVATE_HOSTS`.
* Files are parsed with `yaml.safe_load`, size-limited and validated exactly
  like API input; untrusted repositories cannot bring executable content.
* Webhooks are authenticated (HMAC / token, constant-time) and rate-limited,
  and only trigger a fetch.
* Automatic runner approval needs a trusted repository *and* proof of the
  device key.
