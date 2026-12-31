# ACP agents

Carrier can drive any agent that speaks the
[Agent Client Protocol](https://agentclientprotocol.com) (ACP): Claude Code
(through `claude-agent-acp`), Codex (`codex-acp`), Gemini CLI, pi
(`pi-carrier-agent`) and others. ACP agents talk JSON-RPC over stdio, so
carrier reaches them through
[acp-web-proxy](https://github.com/comtihon/acp-web-proxy), which runs next to
the agent and serves it over a WebSocket. Carrier is the ACP client.

An agent definition uses ACP when it has `protocol: "acp"`. It then runs in
one of two places:

| Where | Runtime | How carrier connects |
|---|---|---|
| a pod or container carrier starts | `docker`, `k8s` (or `local`) | carrier spawns it with `ACP_PROXY_TOKEN` in its env and opens `ws(s)://<agent>/acp` with that token. The image must run acp-web-proxy in front of the agent. |
| a user's machine (a **runner**) | `runner`, or `pool` ([Runtime pools](agent-pools.md)) | the machine dials carrier and keeps a control socket open; carrier asks it for a data socket per ACP connection. |

Both cases speak the same protocol. The rest of the step (output extraction,
meta-LLM gate, output mapping) is the same as for any agent: see
[Agents → How an agent step runs](agents.md#how-an-agent-step-runs).

## How an ACP step runs

1. Carrier takes a [concurrency](agents.md#concurrency-limits) slot of the agent
   and then one of the machine, if they have limits. A runtime out of quota is handled before that, by the
   workflow's quota queue (see [Usage limits](#usage-limits)).
2. It opens a connection and sends `_proxy/launch` (with `agent` = the
   definition's `acp_agent`, and the workspace for a runner), then
   `initialize`, and `authenticate` when `agent_input.acp_auth_method` is set.
3. `session/new` with the working directory, the agent's MCP servers and
   `_meta`:
    - `_meta.carrier` — the agent config (tools, MCP servers, grants, run and
      task id). pi-carrier-agent reads it, its system prompt included; other
      adapters ignore it.
    - `_meta.systemPrompt` — the system prompt, appended to Claude Code's
      preset (claude-agent-acp's slot). For an agent that is not known to read
      its [system prompt](#system-prompt) from `_meta`, it is in the first
      prompt instead.
    - `_meta.claudeCode.options` — `agent_input.claude_code_options`, Claude
      Agent SDK options such as `disallowedTools`, held to the agent's grants
      ([below](#what-a-claude-code-session-may-use)).
4. It sets `acp_session_mode` and `acp_config_options` if configured, then
   sends the task as one `session/prompt`: the main ask (`request`, `task` or
   `prompt` from the input) first, then every other input key as a `##`
   section.
5. `session/update` notifications stream into the run's progress
   (`_agent_progress_<step>`, flushed every 2 s; the UI's Live view). The
   agent's text between tool calls, its plan, and one line per tool call:
   `🔧 <title>: <input>` where the input is the command (or its description)
   for a terminal tool, the path for a file tool, and the first few
   `key=value` arguments otherwise. Input that arrives after the call starts
   (Claude Code streams it) adds a second `🔧` line once. A failed call adds
   `⚠️ tool failed: <title> — <first line of the error>`. Inputs and errors
   are redacted (credential shapes, `*TOKEN*=`/`--password`-style values,
   auth headers, URL passwords) and cut to one line of at most 160/200
   characters. Permission requests and questions are answered as below.
6. When the turn ends, messages that the orchestrator queued for the agent
   meanwhile are sent as follow-up turns in the same session (at most 10).
   If the step has an `output_mapping` and the answer contains none of its
   fields, carrier asks once more for a JSON object with them.
7. The raw output is `{result, token_usage?, workspace_s3_path?, workspace?,
   stop_reason?}`. `result` is what the agent said after its last tool call.

The proxy numbers and buffers every frame, so a dropped socket is resumed with
replay. After a carrier restart the step re-attaches to the same connection
by id; if the connection is gone, it loads the session again (`session/load`, or
`session/resume` for an agent that offers only that).

### System prompt

An agent gets its system prompt (its role, with the output protocol and whatever
else carrier appends) in one place:

| Agent, by the `agentInfo.name` of its `initialize` answer | Place |
|---|---|
| `claude-agent-acp`, `claude-code-acp` (with any npm scope) | `_meta.systemPrompt` |
| `pi-carrier-agent` | `_meta.carrier.system_prompt` |
| any other: Codex, Gemini CLI, your own | the top of the first prompt, as `## Your instructions`, before `## Your task` |

An agent that does not say its name is taken for Claude Code when the
definition's `acp_agent` is `claude`; otherwise it gets the prompt. A session that
is continued is not told again in a prompt: it is in its history.

`agent_input.system_prompt_in_prompt` overrides this: `true` puts it into the first
prompt of any agent and leaves it out of `_meta`; `false` never puts it into a
prompt, for an agent of your own that reads `_meta`. An agent that does not read
it there then works without its role.

### Permission requests

Runs are headless, so carrier answers `session/request_permission` itself:
it allows (once) unless the tool call runs a blocked command or its ACP tool
kind is rejected; then it rejects and logs "permission refused" in the
progress. Blocked commands are the `AGENT_TOOLS` commands the agent was not
granted plus `agent_input.blocked_commands`. Rejected kinds come from
`agent_input.reject_tool_kinds` (`edit`, `delete`, `move`, `execute`,
`fetch`, …).

### What a Claude Code session may use

What an agent is granted in carrier decides: its `mcp`, `tools` and
`datasource` add-ons, or what a dynamic step grants the job. Claude Code would
also load what it finds on its machine, so carrier sets these in
`_meta.claudeCode.options`, over whatever the definition says:

| Option | Value | Effect |
|---|---|---|
| `strictMcpConfig` | `true` | Only the MCP servers of `session/new`: none from the machine's or a repository's configuration, no plugins, no claude.ai connectors. `mcpServers` in `claude_code_options` is dropped |
| `settingSources` | `["project"]` (`[]` if the definition names sources without `project`) | The machine's own settings, with their allow rules and hooks, are not loaded. A repository's `CLAUDE.md` and settings in the session's directory are |
| `disallowedTools` | the definition's, plus `Bash(<command>:*)` for each blocked command | An ungranted command is refused also where Claude Code does not ask for permission |

An agent that needs such a command (`jq`, `python3`, `kubectl`, …) gets the tool
in its `tools` add-on. `AGENT_MACHINE_ACCESS` names agents (`*` = all) that keep
the options of their definition, to switch over in steps.

This limits the session, not the machine. A deny rule matches the text of a
command, so a shell can still start a program in another way (`bash -c`, a
script), and it can read the files and use the logins of its OS user. A tool
without a `command` in `AGENT_TOOLS` is never blocked. Other adapters (Codex,
Gemini CLI) ignore these options. See [Isolation](#isolation).

### Questions

An agent can ask a human with the `_carrier/ask` extension request
(`{question, options?}`). Carrier shows it like any agent question (run state
`_pending_question`, Slack when approvals are configured; in a dynamic
workflow the meta-agent gets it first) and waits up to 30 minutes for the
answer.

## Agent options

Keys of `agent_input` that ACP steps read. All are optional.

| Key | Meaning |
|---|---|
| `acp_cwd` | Session working directory. Default: `/workspace` in a pod; on a runner `<runner workspace>/<run_id>`. |
| `acp_session_mode` | Mode set with `session/set_mode` on every new or loaded session. The step fails if the adapter refuses it. |
| `acp_config_options` | `{configId: value}`, each set with `session/set_config_option`, e.g. `{"reasoning_effort": "low"}` for codex-acp. The model belongs in `model`. Refused on a new session: the step fails; on a reloaded one: logged and ignored. |
| `acp_auth_method` | ACP `authenticate` method id, sent after `initialize`. |
| `claude_code_options` | Passed as `_meta.claudeCode.options`, held to [the grants](#what-a-claude-code-session-may-use). |
| `model` | The model, such as `claude-opus-5-6`. Claude Code gets it as `_meta.claudeCode.options.model`; for other adapters it is set as the session's `model` option. An agent that refuses it fails the step, except in a pool and where it does not say what it is: logged there. Empty: the default of the machine's login. |
| `system_prompt_in_prompt` | Where the [system prompt](#system-prompt) goes: `true` = the first prompt, `false` = only `_meta`. Not set: carrier decides by the agent. |
| `blocked_commands` | More commands whose permission requests are rejected. |
| `reject_tool_kinds` | ACP tool kinds whose permission requests are rejected. |
| `runner_wait_s` | How long to wait for an offline runner. Default `ACP_RUNNER_WAIT_S` (600). |
| `pool_grace_s`, `pool_wait_s` | [Runtime pool](agent-pools.md#timing) timing. |
| `workspace_exclude` | Tar patterns kept out of a runner's workspace upload. |

## Runners: agents on users' machines

A **runner** is acp-web-proxy on a machine carrier cannot reach (a laptop, a
VM behind NAT), offering the coding agents installed there (Claude Code,
Codex, Gemini CLI) to carrier, or running in one of its container images
(below). Ask Claude Code *"install acp-web-proxy and connect it to
https://carrier.example.com"*, or run:

```bash
npx -y github:comtihon/acp-web-proxy install https://carrier.example.com
```

### Enrollment

1. The machine posts an enrollment (`POST /api/v1/acp/runners/enrollments`)
   and gets a 6-digit **approval number** and a poll token. It shows the
   number. The enrollment expires after `ACP_RUNNER_ENROLLMENT_TTL_S`
   (default 600 s).
2. A signed-in user with WRITE (and one of `ACP_RUNNER_ENROLL_ROLES`, when
   set; super admins always may) enters the number in carrier-bridge
   (Runners → Approve device), sees the machine's details and approves or
   denies. They choose a name, visibility, team and which of the machine's
   agents to add.
3. The machine polls with its poll token and receives its runner credential
   once. The number only selects the enrollment; the credential goes only to
   whoever holds the poll token, which never leaves the machine. Numbers and
   secrets are stored hashed.

The approver owns the runner (private by default) and the agent definitions
created for it (`default_runtime: "runner"`, `runner_id`, `protocol: "acp"`,
`acp_agent`). More agents of the machine can be added later with
`POST /api/v1/acp/runners/{id}/agents {acp_agent, id?, name?}`. Only someone
who can see a runner can point an agent at it. Deleting the runner revokes
its credential at once; the machine can also remove itself
(`DELETE /api/v1/acp/runners/self`).

### Connection

The runner dials carrier (`/api/v1/acp/runners/connect`, the control socket)
and reconnects with backoff. For each ACP connection carrier sends
`_proxy/open` and the runner dials a data socket back
(`/api/v1/acp/runners/connect/connections/{id}`). A step waits up to
`ACP_RUNNER_WAIT_S` (or `agent_input.runner_wait_s`) for an offline runner to
come online, and survives socket drops (replay) and carrier restarts
(re-attach). Live runner sockets are held in memory: **serve runners from a
single replica.** On Cloud Run, an old instance stays up after a deploy for as
long as a runner's websocket is open. The *instance takeover* sends the
runners to the new instance: the old one closes their sockets with 4000
(acp-web-proxy reconnects) and exits, and the new one re-attaches its runner
steps (see [Deployment: one serving instance](deployment.md#one-serving-instance-instance-takeover)).

When a run's agents are cleaned up while a step still drives an agent on a
runner (the run is terminated, a dynamic job attempt is closed because its
parent was taken over or stopped), carrier sends `_proxy/close
{connection_id}` on the control socket: the proxy shuts the connection down
and stops the agent. Revoking the run's credentials alone would leave the
agent working on without them.

#### When a runner restarts while an agent works

The agent is gone with the old process, so the step fails. Its error says that the
runner restarted, that a frequent cause is running out of memory, and not to repeat
the same heavy command. In a [dynamic step](nodes.md#dynamic) the next attempt gets
that text, and so does a new job that the meta-agent plans instead.

Carrier concludes it when the runner no longer knows the connection and has
connected anew since the connection was last open. Carrier does not know the cause:
look at the machine, for example for `OOMKilled` in `docker inspect`. After more than
8 minutes without the runner, its proxy may as well have ended the idle agent by
itself; the error then says "probably" and nothing is counted.

A runner has two more fields once this has happened. They survive carrier restarts:

| Field | Meaning |
|---|---|
| `restarts_while_working` | restarts that interrupted an agent's turn, each counted once, however many agents it stopped |
| `last_restart_while_working` | when carrier noticed the last one |

Each is also logged as a warning with the runner's name. A connection that is
resumed after a network failure or a carrier restart does not count. Neither does a
runner that shuts down in order: it ends its connections first.

### Agent logins

A machine that is online can still have an agent nobody signed in to. The proxy
checks that without using tokens and reports it per agent, on connecting, every
10 minutes, and as soon as the agent itself says otherwise. Carrier shows it as
`agent_auth` of the runner, and as `signed_in` and `auth_checked_at` of a pool
member:

```json
"agent_auth": {
  "claude": {"signed_in": "no", "checked_at": "2026-12-28T15:00:00Z"},
  "gemini": {"signed_in": "unknown", "checked_at": null}
}
```

- `unknown` means the machine cannot tell, or runs an acp-web-proxy that does not
  report logins yet. Such an agent is used like one that is signed in.
- An agent that is signed out is passed over when carrier chooses the machine:
  for the default agent and other agents without a runtime of their own, and in a
  [runtime pool](agent-pools.md#how-a-step-picks-a-member). It is chosen only
  when there is nothing else.
- A step whose agent names the machine itself (`default_runtime: "runner"`)
  always runs there, whatever its login. The agent decides, so a login made a
  moment ago works at once.
- A step that finds its agent signed out fails with where and how to sign in:
  ``Claude is not signed in on machine 'airteam-box'. Run `claude auth login` there
  as the user that runs acp-web-proxy.``

The state of a machine that is offline is the last one it reported. Only the
state and its time are sent and stored, nothing about the account.

### Availability and quota

`availability` says per agent whether it can start work now, or the first thing in
the way. A pool member has the same field for its own agent.

| `state` | Meaning |
|---|---|
| `available` | online, signed in, in quota, and a slot is free |
| `unchecked` | nothing is known to be in the way, but the login is `unknown` |
| `busy` | all slots of its [concurrency limit](agents.md#concurrency-limits) are taken |
| `out_of_quota` | it hit its usage limit; `limits` says until when |
| `signed_out` | nobody is signed in |
| `offline` | the machine is not connected |

`slots`, `slots_used` and `waiting` count the runs under the machine's concurrency limit; they
are `null` without one.

`quota` is what the agent last said about its account, for example
`{"label": "5-hour limit", "used_percent": 62, "resets_at": "…", "seen_at": "…"}`.
Carrier does not ask for it: adapters report it while a step runs, so `seen_at` is
the time of the last step. A window that was reset since is left out, and signing
out clears it. Balances, amounts of money and account names are not stored. What
there is depends on the adapter:

| Adapter | Reports |
|---|---|
| `claude-agent-acp` with ACP's `quota/status_update` (0.120.1) | every window with its usage |
| older `claude-agent-acp` (`_claude/rateLimit`) | the window that limits the account now, with its reset time; its usage near the limit, or for every window with a recent Claude Code |
| `@agentclientprotocol/codex-acp` (2.18.0) | every window with its usage |
| `@zed-industries/codex-acp` (deprecated) | nothing |
| any, with an API key | nothing |

### Run directories on the machine

A step on a runner works in `<runner workspace>/<run_id>` (unless the agent
sets `agent_input.acp_cwd`). Carrier records that directory in the run document
(`runner_workspaces` field: `{step_id, runner_id, dir, recorded_at}`) and asks
the machine to delete it via `_proxy/remove_workspace {dir}` on the control
socket in these cases:

| Trigger | Workspace removed? |
|---|---|
| Run completed | Yes |
| Run cancelled or rejected | Yes |
| Run deleted (API) when already in a final status | Yes |
| Dynamic job attempt finished successfully | Yes |
| Dynamic job attempt cancelled (terminate/cancel-by-terminate) | Yes — attempt ids are fresh UUIDs, never resumed |
| Run failed (to allow retry / restart-from-step) | **No** |
| `terminate` API call on a parent run (marks run as failed) | **No** |
| Run waiting (`waiting_approval`, `waiting_agent`, etc.) | **No** |
| Dynamic job attempt failed | **No** — may be retried by parent re-dispatch |
| Dynamic job attempt waiting for approval (`needs_input`) | **No** — still active |

A directory set with `agent_input.acp_cwd` is never removed by carrier.

**Failed and terminated runs:** carrier does **not** remove the workspace
so a retry or restart-from-step can resume in the same directory. The proxy's
own periodic sweep is the backstop: it deletes directories whose session ended
more than `workspace_autoclean_days` ago.

**Runs that wait:** the proxy cannot see that a run waits, and its sweep goes by
the last use. Carrier therefore sends each machine the directories that
unfinished runs have on it (`_proxy/keep_workspaces {dirs}`): when the machine
connects, and every hour. The sweep leaves those alone, however long the run
waits. An older proxy does not know the method (carrier logs that once per
connection); there, a run that waits longer than `workspace_autoclean_days` loses
its directory.

**Restart from a completed run:** when `restart-from-step` is called on a
completed run, the workspace has already been removed on completion. The step
starts from a fresh workspace on the machine. If the s3 add-on is configured,
the archived copy is restored before the step starts.

The machine decides, with `workspace_autoclean_days` in its `config.yaml`: `-1`
keeps everything and refuses carrier's request (carrier logs `workspace kept`
with the reason), any other number allows it. Newer versions of an installed
acp-web-proxy use `7` when nothing is set, older ones `-1`. A directory a
connection still uses is never deleted, and an older proxy answers "unknown
method". A machine that is offline when the run ends, or a carrier restart in
between, leaves the directory to the proxy's own sweep.

> **Warning — `workspace_autoclean_days: 0`:** Setting this to `0` tells
> acp-web-proxy to delete a run directory the moment its ACP connection
> closes. Because carrier multi-step and paused (waiting_approval, waiting_agent)
> runs close and re-open their connection between steps, `0` can remove the
> directory mid-run, before carrier's next list names it. Use a value of `1` or more for machines that run carrier
> workflows.

Retrying a failed run whose directory was already removed (for example by the
sweep) starts the retried steps in an empty directory (or from the workspace
archive, with an `s3` addon).
Files agents write outside the workspace (for example under `/tmp`) are not
covered.

### Claude Code and Codex in a container

acp-web-proxy ships two agent images, documented in
[acp-web-proxy docs/images.md](https://github.com/comtihon/acp-web-proxy/blob/main/docs/images.md):

| Image | Dockerfile | Agent (`acp_agent`) |
|---|---|---|
| Claude Code via `claude-agent-acp` | [`images/claude/Dockerfile`](https://github.com/comtihon/acp-web-proxy/blob/main/images/claude/Dockerfile) | `claude` |
| Codex via `codex-acp` | [`images/codex/Dockerfile`](https://github.com/comtihon/acp-web-proxy/blob/main/images/codex/Dockerfile) | `codex` |

Use them in either of two ways:

- **As a runner** (dial-out; Cloud Run, a VM, any host carrier cannot reach):
  enroll once with `install <carrier url> --no-service --updates off`, approve
  the number as above, then start the container with `run`. The runner's home
  (`/var/lib/acp-web-proxy`: config, credential, device key) must survive
  restarts — a volume, or the three files mounted as secrets.
- **As the image of a `protocol: "acp"` agent** on the `docker` or `k8s`
  runtime: the image's default command serves the agent at `/acp` behind the
  `ACP_PROXY_TOKEN` carrier sets when it spawns the container.

Logins are passed as environment at run time, never baked in: for Claude Code
`CLAUDE_CODE_OAUTH_TOKEN` (a Claude subscription, from `claude setup-token`,
valid about a year) or `ANTHROPIC_API_KEY`; for Codex `CODEX_API_KEY` /
`OPENAI_API_KEY`, or a ChatGPT login kept in a persistent `CODEX_HOME`. A
subscription that runs out of quota fails the run or parks it until the quota
is back, as the workflow's [`fail_on_quota`](workflows.md#usage-limits-and-credits-fail_on_quota) says. A container loses its files on restart, so give such an agent the
**s3** [add-on](add-ons.md) to keep the step workspace between turns.

### Add-ons on a runner

- **s3** — the same workspace a pod agent gets
  (`gs://<bucket>/<path>/workspace.tar.gz`): carrier signs a GET and a PUT URL
  for it and passes them in `_proxy/launch` `config.workspace`; the proxy
  restores the step directory before the agent starts and uploads it after
  every turn (acp-web-proxy ≥ 0.3). The machine needs no bucket access. Signing
  needs a credential that can sign — under Workload Identity,
  `roles/iam.serviceAccountTokenCreator` for the backend's service account on
  itself; without it the step runs unsynced and says so in its progress. The
  URLs are valid for `ACP_RUNNER_WORKSPACE_URL_TTL_S` (default one day, at most
  seven). The step directory must be inside the workspace the machine
  reported. The step output's `workspace` lists where the archive is and which
  files the step added, modified or deleted.
- **datasource** — works; the machine is handed `BASE_URL/mcp/datasources`
  (not the cluster-internal callback address) with the scoped grant.
- **mcp** — HTTP/SSE servers work when their URL is reachable from the
  machine and need no carrier credential. Servers that carry a credential are
  withheld unless the credential broker (`MCP_BROKER_ENABLED`) proxies them.
  Stdio servers are dropped by the proxy's default runner policy
  (`allow_stdio_mcp: false`).
- **tools** — the grant reaches the agent in `_meta.carrier.tools`, which only
  pi-carrier-agent reads; tool secrets are never sent to a machine.

Shared memory (`brain_access`) works too: the machine gets
`BASE_URL/mcp/brain` with its grant.

### Isolation

A runner gets no carrier-side credentials: no step `env_vars`, no backend API
keys, no tool secrets, no raw MCP tokens. A brokered LLM grant is the only
credential it may receive.

Grants are scoped per agent definition inside carrier — a step gets only its
own agent's MCP servers and data source operations — but every agent on one
machine runs as the same OS user, with a shell. Claude Code sessions do not load
that user's own MCP servers and settings
([details](#what-a-claude-code-session-may-use)); other agents do. Treat a
machine as one trust domain: what is granted to one agent on it (data source
grants, MCP bearer tokens) and the user's files and logins are reachable by
every agent that runs there. Put agents
that must not share access on different machines. Details:
[acp-web-proxy docs/runners.md](https://github.com/comtihon/acp-web-proxy/blob/main/docs/runners.md#isolation-between-agents-on-one-machine).

Runners need `/mcp/datasources` reachable at `BASE_URL`: its host is accepted
alongside the callback address, so the static `MCP_DATASOURCES_API_KEY` (all
sources) is usable wherever `BASE_URL` is — keep it secret accordingly.

### Runner API

| Route (`/api/v1/acp/runners`) | Who | What |
|---|---|---|
| `GET /info`, `GET /install.md` | public | discovery for `acp-web-proxy install`, instructions for an AI agent |
| `POST /enrollments`, `GET /enrollments/{id}/poll` | the machine | enroll, then fetch the credential |
| `POST /enrollments/lookup {code}` | signed-in user | find the waiting machine |
| `POST /enrollments/{id}/approve`, `/deny` | WRITE (+ enroll roles) | decide |
| `GET /`, `GET /{id}` | who can see it | runners with status, agents, [logins](#agent-logins), version, limits, [restarts](#when-a-runner-restarts-while-an-agent-works) |
| `PATCH /{id}` | who may edit it; the owner for visibility and auto-update | `name`, `visibility`, `team_id`, `agent_concurrency`, `proxy_auto_update` |
| `DELETE /{id}` | the owner | revoke |
| `POST /{id}/agents` | who can see it | create an agent definition for one of its agents |

## Runner versions (acp-web-proxy updates)

Carrier decides which acp-web-proxy release each runner runs: a global
default plus an optional target per runner, each a release tag pinned to its
commit. A connected runner that runs another commit is asked to update over
its control socket (`_proxy/update {ref, sha}`) right away, and an offline one
when it next connects. The machine stays in charge: it updates only when its
own `config.yaml` allows it (`updates.mode: carrier`, the default; `off`
refuses; for containers see
[its images](https://github.com/comtihon/acp-web-proxy/blob/main/docs/images.md)),
installs only from its configured source, waits until its agents are
idle, and rolls back on its own if the new version does not connect. Progress
comes back as `update_status` (`requested`, `accepted`, `waiting`,
`installing`, `restarting`, `done`, `failed`, `refused`, `unsupported`). A
release that failed on a runner is not asked for again on reconnect; retry it
explicitly. One it refused is asked for again once its updates are turned on.

| | REST (`/api/v1/acp/runners`) | Management MCP |
|---|---|---|
| See versions, targets and update states | `GET /proxy-version` (also `proxy` on every runner; with the [logins](#agent-logins)) | `list_runner_versions` |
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

### Auto-update (new releases)

Every runner has `proxy_auto_update` (on by default; the "Enable proxy
autoupdate" checkbox of a runner agent in the UI). Carrier's release watcher
asks GitHub for the latest release of `ACP_PROXY_REPO` every
`PROXY_RELEASE_CHECK_INTERVAL_S` (one replica at a time, by a lease in Mongo;
an unchanged release costs a 304 thanks to its ETag) and takes it only when:

- its tag is a plain `vX.Y.Z`, it is neither a draft nor a pre-release, and it
  is newer than the current default;
- it was published by the release workflow (`PROXY_RELEASE_REQUIRE_BOT`,
  `PROXY_RELEASE_BOT_LOGINS`);
- it is at least `PROXY_RELEASE_SOAK_S` old, so a bad release can be pulled
  first.

The tag is then pinned to its commit, made the default, and runners that follow
the default are asked to update (offline ones when they connect). Precedence:
a release set on a runner itself always wins; with auto-update off and no
release of its own, a runner is never asked to update; each release is applied
once, so an operator who moves the default back keeps it there until the next
release. `PROXY_RELEASE_CHANNEL=staging` follows the pre-releases
`vX.Y.Z-staging.N` of the `staging` branch instead, by the same rules, and never
takes a plain release. Where builds are frequent, lower `PROXY_RELEASE_SOAK_S`: only
the newest one counts. The last check (`result`: `applied`, `current`, `soaking`, `skipped`,
`no_release`, `error`) is under `auto_update.last_check` in
`GET /proxy-version` and `list_runner_versions`. `PROXY_AUTO_UPDATE_ENABLED=false`
stops the watcher.

## Usage limits

When a subscription agent runs out of quota mid-step, the step ends with the
limit, classified from the adapter's structured signal: the session is closed,
the concurrency slot freed, and the runner remembers the limit (shown on the
runner and its pool). The workflow's `fail_on_quota` decides what happens next:
the run fails, or it is parked in the runtime's queue and the step runs again
when the quota is back
([usage limits](workflows.md#usage-limits-and-credits-fail_on_quota)).

The stopped step leaves a checkpoint in the run's state
(`_quota_checkpoint_<step id>`): its ACP session, its working directory, the
run that names its workspace archive, the agent's last plan and its last
progress lines. The next attempt (the same step of a parked run, or a dynamic
job's next attempt, which is a new child run) goes on from it:

- **Files.** On a runner it works in the same directory on the machine, where
  the files still are. With an `s3` addon it restores and uploads the same
  archive as the first attempt (`{workflow_id}` in the path stays the first
  attempt's run); the proxy uploaded it when the stopped turn ended.
- **Conversation.** It takes up the stopped session (with this attempt's grants)
  and tells the agent to continue: with `session/load` when the agent has the
  `loadSession` capability, else with `session/resume` when it has
  `sessionCapabilities.resume` (e.g. deepseek-harness). An agent with neither,
  one that refuses (e.g. a pod whose session store is gone) or another machine gets a new session whose first prompt has the task
  plus the earlier attempt's plan and last steps.

A checkpoint from another agent is ignored; one from another machine or ACP
agent keeps only the plan, the progress and the archive. It is removed when
the step finishes.

| Kind | Detected from | What carrier does |
|---|---|---|
| `usage_limit` | Claude's `_claude/rateLimit` updates or its "resets 3pm (Europe/Berlin)" message; Codex's "Try again at 3:42 PM" (in the runner's time zone) | end the step with the limit; the lock lasts until the reset (+`USAGE_LIMIT_RESUME_MARGIN_SECONDS`), without a reset time `QUOTA_RETRY_SECONDS` |
| `quota_exhausted` | out of credits, spend cap, plan does not include it | end the step with the limit (out of credits); the lock lasts `QUOTA_RETRY_SECONDS` |
| `rate_limited`, `overloaded` | a 429 / overload the adapter did not absorb | retry in the same session after 1, 2, 4 … minutes (at most 15); after 5 tries, treated like `usage_limit` |

Messages without the adapter's structured signal (Codex's "You’ve hit your
usage limit … try again at 4:42 PM." without `codex_error_info`, a plain 429)
are recognised from their text one level up, by the same rules.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `ACP_RUNNERS_ENABLED` | `true` | Accept runners |
| `ACP_RUNNER_ENROLLMENT_TTL_S` | `600` | How long an approval number is valid |
| `ACP_RUNNER_ENROLL_ROLES` | empty | Roles allowed to approve machines on top of WRITE; empty = anyone with WRITE |
| `ACP_RUNNER_WAIT_S` | `600` | How long a step waits for an offline runner |
| `ACP_RUNNER_WORKSPACE_URL_TTL_S` | `86400` | Validity of the signed workspace URLs (max 7 days) |
| `ACP_PROXY_REPO` | `comtihon/acp-web-proxy` | Where release tags are looked up |
| `PROXY_AUTO_UPDATE_ENABLED` | `true` | Run the release watcher |
| `PROXY_RELEASE_CHECK_INTERVAL_S` | `3600` | How often it checks |
| `PROXY_RELEASE_CHANNEL` | `stable` | `stable`: releases; `staging`: the newest pre-release `vX.Y.Z-staging.N` |
| `PROXY_RELEASE_SOAK_S` | `3600` | Minimum release age |
| `PROXY_RELEASE_REQUIRE_BOT` | `true` | Take only releases published by `PROXY_RELEASE_BOT_LOGINS` (default `github-actions[bot]`) |
| `ACP_POOL_GRACE_S`, `ACP_POOL_WAIT_S` | `120`, `0` | [Runtime pool](agent-pools.md#timing) timing |
| `UI_BASE_URL` | unset | carrier-bridge URL, for the approval link a runner prints |

Protocol and enrollment details from the machine's side:
[acp-web-proxy docs/runners.md](https://github.com/comtihon/acp-web-proxy/blob/main/docs/runners.md).
