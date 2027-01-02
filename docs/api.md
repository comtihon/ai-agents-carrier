# API

```
# Workflows
GET    /api/v1/workflows                      list workflows; `include_system=false` hides those of integrations (super admins, also for runs, groups, agents)
POST   /api/v1/workflows                      create workflow
GET    /api/v1/workflows/{id}                 get workflow
PUT    /api/v1/workflows/{id}                 update workflow
DELETE /api/v1/workflows/{id}                 delete workflow
POST   /api/v1/workflows/{id}/duplicate       copy it: body {name?} or {}; new id, enabled false, no pack marker (201)
GET    /api/v1/step-types                     step types the caller may use: {step_types: [{type, label, integration, trigger, ...}]}

# Runs
PUT    /api/v1/workflows/{id}/star            star it for the caller; DELETE removes the star
GET    /api/v1/workflows/runs                 list runs, newest first; `starred_first=true`: those of starred workflows before the rest
POST   /api/v1/workflows/runs                 start a run
GET    /api/v1/workflows/runs/groups          runs grouped by workflow, newest group first: {groups: [{workflow_id, workflow_name, workflow_integration, latest, counts: {completed, failed, running}, total}], total}; limit, offset, search, exclude_workflow_ids
GET    /api/v1/workflows/runs/{id}            get run status
GET    /api/v1/workflows/runs/{id}/trace      steps entered, LLM and tool calls, tokens, latency and errors (see "Trace" below)
POST   /api/v1/workflows/runs/{id}/approve    approve a paused run
POST   /api/v1/workflows/runs/{id}/reject     reject a paused run

# Agents
GET    /api/v1/agents                         list registered agents
GET    /api/v1/agents/roles                   roles an agent can have: {roles: [{name, listed, agents}]}
POST   /api/v1/agents                         register an agent
GET    /api/v1/agents/{id}                    get agent definition
PUT    /api/v1/agents/{id}                    update agent definition (of a built-in one only the settings, 422 for another prompt; 403 for `carrier-default`)
DELETE /api/v1/agents/{id}                    delete agent definition (403 for the built-in ones; see agents.md)
POST   /api/v1/agents/builtin/open            create the built-in coder, validator and bug spotter where they are missing → {agents: [{id, outcome: created|kept}]}; 409 when somebody made an agent with one of the ids (super admin)
GET    /api/v1/agent-runtimes/concurrency     holders and queue of limited agents and machines
GET    /api/v1/concurrency/limits             all concurrency limits you can see (see "Concurrency limits" below); kind=workflow|agent|runtime, key
POST   /api/v1/concurrency/limits             add one: {kind, limit, workflow_id | agent_id | runner_id + acp_agent} (409 if there is one)
PUT    /api/v1/concurrency/limits/{key}       change it: {limit}
DELETE /api/v1/concurrency/limits/{key}       remove it
GET    /api/v1/quota-locks                    runtimes out of quota: {locks: [{key, locked_until, kind, message, active, queue, ...}]}
POST   /api/v1/quota-locks/resume             lift a lock now (credits added): body {key}; resumes the first queued run (404 no lock)

# Scripts (Python script library)
GET    /api/v1/scripts                        list scripts; `search`: words in name, description and code, best match first
GET    /api/v1/scripts/ai-search              whether a model can look for scripts: {available, reason}
POST   /api/v1/scripts/ai-search              body {messages: [{role, content}]}; {answer, scripts} (503 when no model is set)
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
ALL    /mcp/management                        MCP tools that manage carrier itself (see mcp-integrations.md)

# Statistics (see statistics.md); period=24h|7d|30d, include_system=true|false
GET    /api/v1/statistics/agents              tokens, steps and workflows of every agent, agents at work now
GET    /api/v1/statistics/runs                runs by outcome, per hour or day, and tokens per workflow; top
GET    /api/v1/statistics/datasources         bytes read and written, risk and source system of every data source
GET    /api/v1/statistics/events              the most used events with their workflows and agents; top
GET    /api/v1/statistics/runtimes            runs, workflows, agents and tokens of every runtime
GET    /api/v1/statistics/runtimes/{key}/usage   the workflows and agents that used one runtime
GET    /api/v1/statistics/teams/{id}          a team's totals (members, super admins); per person for its admins
GET    /api/v1/statistics/scripts             who uses every script, its creator and its last use
GET    /api/v1/statistics/scripts/{id}        the same for one script

# Chat (see "Chat" below); 503 for all but the drafts unless CHAT_ENABLED is set
POST   /api/v1/chat                           body {message, thread_id?}; answers a stream of events
POST   /api/v1/chat/resume                    body {thread_id, answers: {"0": "...", ...}}; the same stream
GET    /api/v1/chat/threads                   the caller's conversations: title, status, latest first
POST   /api/v1/chat/threads                   begin one without a message
GET    /api/v1/chat/threads/{id}              one with its messages; PUT {title} renames, DELETE deletes it
GET    /api/v1/chat/usage                     what the caller and their team used, and their caps
GET    /api/v1/chat/usage/all                 everybody's (super admin)
GET    /api/v1/chat/tools                     what the settings can allow (super admin)
GET    /api/v1/drafts/workflows               the caller's drafts of workflows
GET    /api/v1/drafts/workflows/{id}          one with its definition, notes and problems; PUT {definition, revision?} changes, DELETE discards it
POST   /api/v1/drafts/workflows/{id}/publish  make it live; 409 when the live one changed since, unless `overwrite: true`
ALL    /copilotkit, /copilotkit/{path}        CopilotKit remote endpoint: info and actions; agents answer 501

# Chat sessions (see "Chat sessions" below); 503 unless CHAT_ENABLED is set; on a machine: permission CHAT_SESSIONS
GET    /api/v1/chat2/capabilities             {user_id, features, visibility, teams}; also while the chat is off; what is not listed does not exist
GET    /api/v1/chat2/agents                   agents on machines the caller may use, their models, whether each can start now; empty without the permission
GET    /api/v1/chat2/sessions                 the sessions the caller sees, those that need them first; scope=mine or shared for a part
POST   /api/v1/chat2/sessions                 body {op_id, title?, goal?, project?, visibility?, team_id?, agent?: {id, model?}}; without agent: the assistant
GET    /api/v1/chat2/sessions/{id}            {session, plan, entries, cursor}; the newest entries
PATCH  /api/v1/chat2/sessions/{id}            body {title?, model?, visibility?, team_id?}; model only with an agent
DELETE /api/v1/chat2/sessions/{id}            close it: the agent ends, what was written stays readable
GET    /api/v1/chat2/sessions/{id}/entries    a page in order: before=<pos> or after=<pos>, limit (at most 100); the newest without either
GET    /api/v1/chat2/sessions/{id}/entries/{entry}/output  the whole of a long text, as text/plain
GET    /api/v1/chat2/sessions/{id}/events     live changes after cursor=<cursor>, a stream
POST   /api/v1/chat2/sessions/{id}/messages   body {op_id, text, mode?, note?}; mode queue (default) or now; note: true is for the people only
POST   /api/v1/chat2/sessions/{id}/interrupt  body {op_id}; end the turn
POST   /api/v1/chat2/sessions/{id}/answers    body {op_id, entry, answer} to a permission, by the id of an option; {op_id, entry, answers: ["..."]} to a question
POST   /api/v1/chat2/sessions/{id}/seen       body {op_id, pos, plan_rev}; how far the caller has read

# Data-source deletion approvals
GET    /api/v1/approvals                      list cases (status / workflow / datasource / run filters)
GET    /api/v1/approvals/pending/count        what the caller can answer: {count, runs}, cases and waiting runs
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
POST   /api/v1/integrations/github/events GitHub App webhook (X-Hub-Signature-256 HMAC, deduped by X-GitHub-Delivery)
GET    /api/v1/integrations/github/setup  GitHub App setup URL: GitHub's redirect after an install (signed state)
GET    /api/v1/integrations/github/manifest/callback  GitHub's redirect after "Create GitHub App" (KMS-sealed single-use state)

# Integrations
GET    /api/v1/integrations/mcp/access-presets  MCP servers, their allowed_tools ceiling, access-level presets and the GitHub App's permission names (any user; no secrets)
GET    /api/v1/integrations/sentry            effective Sentry settings, their source and status (super admin; no secret values)
PUT    /api/v1/integrations/sentry            store a UI override, used instead of the deployment's (super admin)
DELETE /api/v1/integrations/sentry            remove the override: the deployment's settings apply again (super admin)
GET    /api/v1/integrations/github            effective GitHub App settings, source and status (super admin; no secret values)
PUT    /api/v1/integrations/github            store a UI override (super admin)
DELETE /api/v1/integrations/github            remove the override (super admin)
POST   /api/v1/integrations/github/test       connection test: GET /app with the App JWT, list installations (super admin)
GET    /api/v1/integrations/github/install-url  GitHub's install page with a signed single-use state (super admin)
POST   /api/v1/integrations/github/manifest   "Create GitHub App": the App manifest and GitHub's page to POST it to (super admin)
GET    /api/v1/integrations/github/installations             connected installations (super admin)
POST   /api/v1/integrations/github/installations/{id}/refresh  re-read one from GitHub (super admin)
DELETE /api/v1/integrations/github/installations/{id}        stop acting on one (super admin)
GET    /api/v1/integrations/github/apps       additional GitHub Apps with source, status, permissions and installations (super admin; no secret values)
PUT    /api/v1/integrations/github/apps/{name}/limits    replace what it may be used for: allow, deny (super admin)
PUT    /api/v1/integrations/github/apps/{name}  add one or change its UI override: app_id, kms_key_version, private_key (super admin)
DELETE /api/v1/integrations/github/apps/{name}  remove what the UI stored; the deployment's App of that name applies again (super admin)
POST   /api/v1/integrations/github/apps/{name}/test      ask GitHub about it anew (super admin)
POST   /api/v1/integrations/github/apps/{name}/manifest  "Create on GitHub": manifest with only the permissions asked for, no webhook (super admin)
GET    /api/v1/integrations/github/app-names  their names, for the workflow editor (write permission; nothing else about them)
GET    /api/v1/integrations/github/policy     routing rules and auto-merge guards, and their `revision` (super admin)
PUT    /api/v1/integrations/github/policy     store them; with the `revision` they were made from, 409 when somebody changed them since (super admin)
GET    /api/v1/integrations/gbrain            effective gbrain settings, their source and status (super admin; never the API key)
GET    /api/v1/integrations/gbrain/brains     the configured brains the caller can reach, each with its status (any user)
GET    /api/v1/integrations/gbrain/server-jobs         the server-wide maintenance jobs, the brains each is enabled for, and which brains share a server (super admin)
PUT    /api/v1/integrations/gbrain/server-jobs/{job}   body {brains: [id, ...]}: enable the job for exactly these brains (super admin)
GET    /api/v1/integrations/gbrain/teams/{id} one team's brain settings, like the global ones (super admin)
PUT    /api/v1/integrations/gbrain/teams/{id} store a team's UI override (super admin)
DELETE /api/v1/integrations/gbrain/teams/{id} remove it: the team's GBRAIN_TEAMS entry, else the global brain, applies (super admin)
PUT    /api/v1/integrations/gbrain            store a UI override, effective immediately (super admin)
DELETE /api/v1/integrations/gbrain            remove the override: the deployment's settings apply again (super admin)
POST   /api/v1/integrations/gbrain/wake       gbrain's wake push (no user auth; X-Gbrain-Timestamp/Nonce/Signature HMAC): poll its outbox now
GET    /api/v1/integrations/{integration}/default-workflows[?team_id=]  the pack's default workflows: [{default_key, workflow_id, state, enabled, awaits_setup, name, ...}] (super admin)
POST   /api/v1/integrations/{integration}/default-workflows/recreate     body {team_id?}: reset them to the pack, keep on/off → {recreated, created} (super admin)
GET    /api/v1/integrations/{integration}/setups        what the integration can set up: {configured, suggested, skipped, targets, setups: [{key, installed, needs_targets, agents, options, needs, ...}]}; `needs_targets`: targets have to be selected for it (super admin)
POST   /api/v1/integrations/{integration}/setups/check  body {targets, options}: the same with the prerequisites of these targets; changes nothing (super admin)
POST   /api/v1/integrations/{integration}/setups        body {setups, targets, options, propose_changes}: install the selected ones and change the options that are given (targets may be empty for setups without `needs_targets`) → {agents, workflows, rules, proposals, open_needs}; 409 while something required is missing (super admin)
POST   /api/v1/integrations/{integration}/setups/skip   body {skipped}: stop (or resume) suggesting them (super admin)

GET    /api/v1/integrations/{integration}/dependents    github, sentry or gbrain: the workflows and agents that need it, whether it is on and can be deleted (super admin)
PUT    /api/v1/integrations/{integration}/enabled       body {enabled}: turn it off or on; its settings stay (super admin)

# Autoclean (super admin; see autoclean.md; the rules are the settings `autoclean`)
GET    /api/v1/autoclean                      the last pass, the size of the trash, whether usage is recorded
POST   /api/v1/autoclean/preview              body: rules, not stored → what they would delete now; deletes nothing
GET    /api/v1/autoclean/log[?limit=]         what was deleted and why, newest first
GET    /api/v1/autoclean/trash                deleted scripts and agents
POST   /api/v1/autoclean/trash/{id}/restore   bring one back, pinned; 409 when its id is taken
GET    /api/v1/autoclean/pins                 what is never cleaned
PUT    /api/v1/autoclean/pins/{kind}/{id}     never clean this script, agent or run
DELETE /api/v1/autoclean/pins/{kind}/{id}     let the rules apply to it again

# Definition repositories (super admin; see definition-repos.md)
GET    /api/v1/definition-repos               list, with sync status (no secrets)
POST   /api/v1/definition-repos               {id, url, ref, path, mode, visibility, team_id, owner_id, trusted, prune, enabled, poll_interval_s, auth} → the repository + webhook_secret (once)
GET    /api/v1/definition-repos/{id}          one, with status and pre-authorised runners
PUT    /api/v1/definition-repos/{id}          change settings; secrets left out are kept
DELETE /api/v1/definition-repos/{id}[?keep_items=true]  remove; its items are deleted (runners revoked) or detached
POST   /api/v1/definition-repos/{id}/sync     fetch and apply now
POST   /api/v1/definition-repos/{id}/webhook-secret  rotate → {webhook_url, webhook_secret} (once)
POST   /api/v1/definition-repos/{id}/confirm-deletions  body {items: ["script:a", ...]}: let these held deletions happen
GET    /api/v1/definition-repos/{id}/conflicts/{kind}/{item_id}  both versions of an item changed in carrier and in git
POST   /api/v1/definition-repos/{id}/conflicts/{kind}/{item_id}  body {keep: "carrier"|"git"}
GET    /api/v1/definition-repos/{id}/restore  what restoring from a backup repository would do
POST   /api/v1/definition-repos/{id}/restore  body {commit, items, enable_workflows}; 409 when git has a newer commit
GET    /api/v1/backup-state[?kind=]           agent, workflow or script: how each item the caller sees is backed up (any user)
POST   /api/v1/webhooks/definition-repos/{id} push notification (no user auth; X-Hub-Signature-256 / X-Gitlab-Token): fetch now

# Connected apps (see connected-apps.md)
POST   /api/v1/apps/connections               an app asks: {kind, name, url, version} → {connection_id, poll_token, code, approve_url, expires_at, interval_s} (no auth)
GET    /api/v1/apps/connections/{id}/poll     the app, Bearer poll_token → {status}, once with {app_id, token}
POST   /api/v1/apps/connections/redeem        {key, kind, name, url, version} → {app_id, token} (no auth; a key works once)
POST   /api/v1/apps/connections/lookup        {id, code} → who asks
POST   /api/v1/apps/connections/{id}/approve  {code, agents} → the app (WRITE)
POST   /api/v1/apps/connections/{id}/deny     {code}
POST   /api/v1/apps/keys                      {kind, name?, agents} → {app, key} (once, WRITE)
GET    /api/v1/apps                           your apps; a super admin sees all
PATCH  /api/v1/apps/{id}                      {workflows?, agents?}: what it may start and use
DELETE /api/v1/apps/{id}                      disconnect; its agents and workflows are deleted
GET    /api/v1/apps/self                      the app, Bearer token: its workflows, agents and their models
DELETE /api/v1/apps/self                      disconnect
POST   /api/v1/apps/self/rotate               → {token}; the old one works until the new one is used
POST   /api/v1/apps/self/runs                 {workflow_id, agent_id?, model?, title, input, images} → {run_id}
GET    /api/v1/apps/self/runs/{id}[?wait=25]  {status, finished, output, error}; waits up to 25 s for the end
DELETE /api/v1/apps/self/runs/{id}            stop it

# Approval callbacks (no auth)
POST   /api/v1/callbacks/{run-id}/approve
POST   /api/v1/callbacks/{run-id}/reject

# Caller
GET    /api/v1/me                             {sub, name, is_admin, is_super_admin, auth_enabled,
                                               team: {id, name, role} | null,
                                               approvals: all | team | personal | none}

# Teams and users (see "Teams" below for who may call what)
GET    /api/v1/teams                          super admin: all; others: own team or []
POST   /api/v1/teams                          {name}                      super admin
PUT    /api/v1/teams/{id}                     {name}                      super admin
DELETE /api/v1/teams/{id}                     409 while resources are shared with it
PUT    /api/v1/teams/{id}/members/{sub}       optional {role: member|admin}
DELETE /api/v1/teams/{id}/members/{sub}
GET    /api/v1/users                          super admin: all; team admin: own team + users in no team
PUT    /api/v1/users/{sub}/approvals          {level: all | team | personal | none}   super admin

# Grants on datasources, agents, workflows (owner, team admin of its team, or super admin)
GET    /api/v1/{datasources|agents|workflows}/{id}/grants
GET    /api/v1/{datasources|agents|workflows}/{id}/grants/candidates   {users: [...], workflows: [...]}
POST   /api/v1/{datasources|agents|workflows}/{id}/grants   {grantee_type: user|workflow, grantee_id, access: read|read_write}
DELETE /api/v1/{datasources|agents|workflows}/{id}/grants/{grant_id}
```

There is no generated description of the API: `/docs`, `/redoc` and `/openapi.json` do not exist.

## Concurrency limits

`GET /api/v1/concurrency/limits` answers `{workflows: [], agents: [], runtimes: []}`. What the
limits mean: [Agents → Concurrency limits](agents.md#concurrency-limits). One entry:

```json
{
  "key": "runner:r1:codex", "kind": "runtime", "name": "build-box",
  "workflow_id": null, "agent_id": null,
  "runner_id": "r1", "runner_name": "build-box", "acp_agent": "codex",
  "limit": 1, "used": 1,
  "holders": [{"id": "…", "run_id": "…", "step_id": "write", "agent_id": "a", "workflow_id": "w",
               "workflow_name": "W", "hidden": false, "acquired_at": "…", "heartbeat_at": "…", "expires_at": "…"}],
  "queue": [{"position": 1, "enqueued_at": "…", "hidden": true, "run_id": null}],
  "source": {"type": "runner", "id": "r1", "name": "build-box", "field": "agent_concurrency.codex",
             "repo": null, "copied_from": null},
  "can_edit": true
}
```

* `queue` entries have the fields of `holders`, with `position` and `enqueued_at` instead of
  `acquired_at`. In entries of a workflow's limit `step_id` and `agent_id` are `null`.
* `hidden: true` is a run the caller may not see: all its ids and names are `null`.
* `used` can be more than `limit` for a while: after the limit was lowered, or a restart.
* `source.repo` names the definition repository the item comes from. `source.copied_from`
  (`{agents: [{id, name}], hidden, at}`) names the agent definitions the limit was copied
  from by [the upgrade](agents.md#upgrading-from-one-queue-per-runtime); `hidden` counts those the
  caller may not see. `source.type` is `agent` for a machine from a repository whose
  limit is that of an agent definition.

Errors: 422 for a `limit` below 1, 404 for an item the caller cannot see and a `key` without
limit, 403 without the right to edit the item (a built-in agent, a read-only workflow, a
machine managed by a repository).

## Refused bodies

A body that does not have the expected form answers 422 with every error in it, at most 20:
`{"detail": [{"type", "loc": ["body", "field", ...], "msg", ...}]}`.

## Who decided

Approving, rejecting, deciding a case and vetoing record who did it. For a signed-in user that is
always the user of the token; `decided_by_name`, `decided_by_id` and `by` in the body are ignored.
They count only for callers that are no user (a service with an API key, or a deployment without
authentication), which act for the person they name.

## Chat

An assistant with the management MCP tools, the tools of the configured MCP servers and the data
sources the caller sees. Every tool runs with the permissions of the caller. The answer is
`text/event-stream`; each event is one `data: {json}` line:

| Event | Fields |
|---|---|
| `token` | `content`: text of the assistant |
| `workflow_started` | `run_id`, `workflow_id`, `workflow_name` |
| `ask_context` | `questions`, `thread_id`: the assistant waits; answer with `/chat/resume` |
| `workflow_draft` | `workflow_id`, `is_new`, `revision`, `message`, `changes`, `definition`: the assistant changed a draft |
| `usage_warning` | `usage`: caps that are nearly used up |
| `done` | `thread_id`: send it with the next message |
| `error` | `message`; with `code: chat_limit` also `resets_at` and `usage`: a cap is used up |

A conversation is stored after every message, belongs to the user who began it and survives a
restart. Closing the connection ends the turn. Lines that begin with `:` keep the connection open and
carry nothing.

[Chat](chat.md) describes the settings, caps and drafts.

## Chat sessions

The work in a session goes on whether somebody looks or not, and over a restart. There are two kinds:

- **With the assistant** (`assistant: true`, `agent: null`): the same model, tools, caps and drafts as [`/chat`](#chat),
  for whoever has READ and WRITE. `title` is empty until the first message, and then the beginning of that. Until then the
  session is not listed.
- **With an agent on a connected machine** (`agent: {id, model}`; `default_runtime: runner`, ACP). The session and its
  directory on the machine stay until it is closed; the agent's concurrency slot is held only during a turn. Off
  unless `CHAT_SESSIONS_ENABLED` is set as well (503, and not listed);
  [Access control](access-control.md#chat-sessions) says who may use them.

`visibility` is `private` (default), `team` or `public`; `capabilities` has those the caller may choose, and `teams`
their team as `{id, name}`. `team_id` can be left out: it is the caller's own. See [below](#shared-chats). `work` of a session
has the runs the assistant started in it, see [below](#chat-work).

`features` is what works for the caller:

| Feature | Means |
|---|---|
| `assistant` | Sessions without an `agent` |
| `questions` | Entries of the kind `question`, and `answers` to them |
| `drafts` | The event `draft`, and `drafts` of a session |
| `work` | The assistant can have agents [work](#chat-work): `work`, and entries of the kind `permission` and `question` of runs |
| `agents` | Sessions with an agent on a machine; `GET /chat2/agents` |
| `permissions` | Entries of the kind `permission` |
| `model` | The model of such an agent can be chosen |
| `interrupt`, `queue` | For every kind of session |
| `notes` | Messages with `note: true` |
| `authors` | `author` and `answered_by` of entries |

### Shared sessions {#shared-chats}

- Every session has `owner: {id, name}` and `can: {act, act_reason?, note, manage}`, which is about the caller. `act`: messages,
  answers and interrupt; `act_reason` says why not. `note`: notes. `manage`: `PATCH` and `DELETE`, for the owner, and for super
  admins once it is shared. Interrupting is allowed with `act` or `manage`. Without it these are a 403.
- A session the caller may not see is a 404 on every route, and an open stream of it ends.
- `author` of an entry `user` and `answered_by` of a `permission` or `question` are `{id, name}`, from the token of whoever
  wrote or answered. Who has no name there, or one with an email address in it, is shown with the id, which is the one of
  the identity provider: if it uses email addresses as ids, that is what the others see. What a body says about them is
  ignored. Without authentication they are `null`.
- A note is an entry `user` with `delivery: "note"`. It can be written in every state but `closed`.
- The first answer counts: another is a 409, `Mira has already answered`. A question of the assistant is answered by the
  person it works for, one of its work by who may decide about the run; 403 for others.
- `drafts`, `last_seen` and the event `draft` are the caller's own.

Sessions with the assistant:

- A tool call is an entry of the kind `tool`: its name as `title`, the arguments as `input`, the result as `output`.
- A question is an entry `{kind: "question", questions: [{question, options}], answers}`. Answer with one text for each, in
  their order. `answers` is `null` while it waits and `[]` when it was called off: by an interrupt, or by another message
  of the person who was asked, instead of an answer. What others write waits until then.
- The event `draft` has `{workflow_id, is_new, revision, message, changes, definition}`, as `workflow_draft` of `/chat`.
  After a restart it may come twice. `drafts` of a session are the ids of the workflows drafted in it, the latest last,
  without those published or discarded since; the drafts themselves are at `/drafts/workflows/{id}`. Secrets are masked
  in the event and not in the draft: load the draft to change it, or the mask is saved with it.
- A message beyond a cap is a 409 that says until when. One that waited already stays in the queue: the session is
  `out_of_quota`, with a notice.
- What the user writes is stored, and given to the model, with the secrets in it masked: messages, answers to questions,
  title, goal and project. That is different on a machine, see below.
- What the assistant says, its questions, the results of its tools and its errors have no secrets that Carrier knows
  or that it finds by their format. In `input` a value is hidden by its name too (`password: …`), and all of `auth_json`.
  The tool itself gets its arguments as the model wrote them. So does the model with its next request: its
  conversation, which no route shows, keeps them until the session is closed.

### Work of a session {#chat-work}

[Work](chat.md#work) is a run, with its page and routes as any other. In the session:

- `work` is `[{run_id, title, status}]`, the latest last, at most 50; `status` is that of the run. In a closed session
  it and the plan stay as they were at the end: ask the run.
- `workflow_id` of the run is `chat-work-…`, a workflow with `readonly: true` and `managed_by: "chat"` (`workflow_managed_by`
  of the run) and without details of the work; those are in the run.
  `POST /workflows` refuses ids that are `chat-work` or begin with `chat-work-` with a 422, and `POST /workflows/runs` a
  run of this workflow with a 403.
- `plan.items` has one item for each work at the top, `{id, title, status, run_id}`, and one for each job of it:
  `{id, parent, title, status, agent: {id, name}, run_id, job_id}`. `run_id` is the run of the work in both. `status` is
  `pending`, `in_progress`, `needs_human` (with `question`), `done` (with `result`) or `cancelled` (with `reason`, which begins with
  `failed:` for a work or job that failed). `result` and `reason` are cut at 400 characters. A job the run took out of its plan is `cancelled`.
- What the run asks is an entry with the id of the work's item as `plan_item`, and is in `open_entries`. Only questions: the kind
  `question`, one for each. Anything to approve: the kind `permission`, the options `approve` and `reject`, and the jobs in its `title`,
  with the names of their agents. Answer
  with `/answers`; a 409 says the run does not wait for it any more. An answer given elsewhere appears in the entry, with
  who gave it in `answered_by`. Neither a message nor an interrupt calls these off.
- When the run ended, there is a `notice` with the `plan_item`, and then a turn in which the assistant tells the result. Nobody wrote a
  message for it, and no cap on `messages` counts it or holds it back; while another cap is used up it waits as a message does, and the
  session is `out_of_quota`. There is none after `stop_work`, unless the work was done before.

### All sessions

What is said of a machine is for those with an agent:

- Every POST carries an `op_id` its client made: 1 to 64 letters, digits, `-` or `_`. Repeating a request
  answers with the first result; the same `op_id` with another body is a 409.
- Messages wait in the order they came, at most 20. `mode: now` puts one first and interrupts the turn.
  After a failure or a spent quota the queue waits until the user writes again. So it does when the user
  may not use the agent any more by the time a message is to be sent; a notice says so.
- When the agent cannot be started right now, because its machine is busy or answers late, that is tried again
  for ten minutes from when the message was written; then the session fails with a notice.
- `open_entries` of a session are the questions that wait for the user. An interrupt calls them off.
- `events` is `text/event-stream`. Each event is `id: <cursor>` and `data: {"event", "data"}` with the
  event `entry`, `append`, `session`, `plan`, `draft` or `reset`; on `reset`, load the session again. The comment
  `: ping` comes after 15 s of silence. The stream ends after 15 minutes: connect again with the last cursor.
- Closing a session takes the agent's grants at once. When its machine is offline or connected to another
  process, the agent is ended once it can be reached; until then its directory stays. With the
  next message an agent whose definition changed is started anew, in the same session if it still is on the
  same machine. One that moved loses its grants then, but when its old machine is offline, it ends only by the
  idle time of acp-web-proxy.
- Secrets carrier knows, and what looks like one by its format or its name (`API_TOKEN=…`, `password: …`,
  `"token": "…"`, `Authorization: …`), are masked in everything the agent says before it is stored, in errors too; less of it in a
  permission request, see below. Text that
  could become one is held until that is clear, at most about 16 KB of it: a longer secret is only masked in
  part. What the user writes to an agent on a machine is kept and sent as it is.
- A permission request shows everything the agent says about the call, and says so when it is cut (at 16384
  characters). There a value is hidden by its name only if it can hardly be anything but a credential, because
  nobody should allow what they cannot see: one of at least six letters, digits and signs such as `-` or `_`
  that is assigned (`password=…`) or quoted (`"password": "…"`). What stays visible, and is **stored like that**:
  `token="$(…)"`, paths, addresses, branches, shorter values, words such as `required` or `production`, names of
  variables (`token=access_token`), and the value after an option and a space (`--api-key …`). Without a digit
  in it, so does an unquoted word that may be a sentence or code (`password: word`, `password = word`,
  `token=getpass()`, `login(token=header)`, `password==word`), and the value of `--secret=` and of a field `secret`
  or `credentials`, which may say which stored secret is meant. An edit is always shown as a whole.
- A permission the agent asks for between two turns is refused, and a notice says so: nobody may be there, and
  the next message must not wait for it.

## Settings

What super admins set at run time, in sections: `GET /api/v1/settings` lists them,
`PUT /api/v1/settings/{name}` takes `{value, version?}`; a field left out of `value` keeps its value, and
`null` resets it.

## Trace

`trace_data` of a run has `llm_calls`, `tool_calls`, `state_transitions`, `token_usage`,
`latency_ms` and `errors`. Every list keeps its first 200 entries and `dropped` counts the rest.
Texts are cut to 300 characters and secrets in them are masked. Time in which a run waits for a
person or a callback is not part of the latency.
