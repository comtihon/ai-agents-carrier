# Example workflows

Six workflows a team can deploy as they are, after filling in their own
repositories, channels and project keys. They live in
[`examples/workflows/`](https://github.com/comtihon/ai-agents-carrier/tree/main/examples/workflows),
next to the data source they share,
[`examples/datasources/github.yaml`](https://github.com/comtihon/ai-agents-carrier/blob/main/examples/datasources/github.yaml).
Every file starts with a comment block: what it does, what to configure, and
which systems it touches.

The workflows for pull requests (review, repair, Dependabot) are not examples:
carrier ships them with its GitHub integration and
[sets them up for you](github-setup.md#set-up-default-workflows). Their files are in
[`crates/integrations/packs/github/`](https://github.com/comtihon/ai-agents-carrier/tree/main/crates/integrations/packs/github).

| Example | Trigger | Nodes it shows |
|---|---|---|
| [Sentry issue to fix PR](#sentry-issue-to-fix-pr) | `sentry_trigger` | `sentry`, `python`, `llm`, agent, `human_approval` with Slack |
| [Fix failed builds on main](#fix-failed-builds-on-main) | `http` (GitHub webhook) | `switch`, `data_source`, `python`, agent, `slack` |
| [Jira ticket to pull request](#jira-ticket-to-pull-request) | `cron` (poll) | `mcp`, `python`, `switch`, agent |
| [Daily merged-PR digest](#daily-merged-pr-digest) | `cron` | `python`, `data_source`, `llm` over a stream, `slack` |
| [Parallel incident triage](#parallel-incident-triage) | `http` | `parallel`, `join`, `http_call`, `switch`, `human_approval`, `workflow` |
| [Incident war room](#parallel-incident-triage) | started by a workflow | `llm`, `slack` |

## Installing an example

Either point `GRAPH_DEFINITIONS_PATH` at a directory holding the files, or
create the workflow through the API (the YAML as JSON):

```bash
python -c 'import json,sys,yaml; print(json.dumps(yaml.safe_load(open(sys.argv[1]))))' \
  examples/workflows/daily-digest.yaml \
| curl -sS -X POST "$CARRIER/api/v1/workflows" \
    -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" -d @-
```

Register the data source
the same way with `POST /api/v1/datasources`; its token is never in the file
(`auth.from_config` names a backend env var, see
[Data sources](data-sources.md)). The agents the examples name (`bugfixer`,
`build-fixer`, `implementer`) are agent definitions you create once
([Agents](agents.md)); each example says what its agent receives and must
return.

Agent steps take their instruction from state, not from step fields: an
earlier `llm` or `python` step writes the task, and `input_mapping` hands it to
the agent as `task` (see [the agent node](nodes.md#agent)).

## How CI tests them

[`tests/examples/`](https://github.com/comtihon/ai-agents-carrier/tree/main/tests/examples)
loads each file with the real loader, compiles it, and runs it to completion
with the production run driver, through its approvals (approve and reject).
Every external system is a stub: the LLM is a scripted fake, agents return
scripted results that still go through carrier's real output handling
(`output_mapping`, required fields), Sentry, GitHub, the service catalog and
Slack approval messages are answered by an in-process HTTP stub, Jira MCP
tools and the Slack provider are mocks. On Linux the `python` steps run in the
real seccomp sandbox. The tests assert which steps ran, what each system was
sent, and what ended up in state.

They run in the unit tier of every PR, and in
[`.github/workflows/examples.yml`](https://github.com/comtihon/ai-agents-carrier/blob/main/.github/workflows/examples.yml):
nightly, on demand, and on any change to `examples/` or `tests/examples/`.
`test_examples_build.py` also checks that every file is ASCII, starts with its
comment block, has a file name equal to its `id`, and that the data source
definitions validate.

The Examples workflow uses GitHub-hosted runners by default. If you set the
`EXAMPLES_RUNNER` repository variable to a self-hosted runner label, update the
runner to [Actions Runner 2.327.1](https://github.com/actions/runner/releases/tag/v2.327.1)
or later to run `actions/checkout@v7` on Node.js 24.

---

## Sentry issue to fix PR

[`sentry-autofix.yaml`](https://github.com/comtihon/ai-agents-carrier/blob/main/examples/workflows/sentry-autofix.yaml)

**Problem.** New errors pile up in Sentry faster than anyone triages them, and
most need a small, testable fix.

**Flow.**

- `trigger` (`sentry_trigger`): a new or regressed `error`/`fatal` issue in the
  `backend` project, at most one run per issue per day.
- `latest_event` (`sentry`, `get_latest_event`): the full latest event.
- `stacktrace` (`python`): keeps the exception, the top 8 frames, release and
  environment.
- `brief` (`llm`): writes the engineer's task into `task`.
- `fix` (`claude-agent` `bugfixer`): reproduces with a test, fixes, opens a PR,
  returns `pr_url` and `summary`.
    - no `pr_url` (gave up or failed): `report_no_fix` comments the reason on
      the issue. End.
- `review` (`human_approval`): Slack message with the PR and approve/reject
  links.
    - approved: `link_pr` comments the PR on the issue and sets
      `resolvedInNextRelease`.
    - rejected: `report_rejected` comments the reviewer's reason. The issue
      stays open.

**Configure.** The Sentry integration ([Sentry](sentry.md)); the `bugfixer`
agent with the GitHub App tool; `SLACK_BOT_TOKEN`, `SLACK_APPROVALS_CHANNEL`
and `BASE_URL` for the approval message; your project slug and repository.
`brain_access: read` lets the agent recall earlier fixes from
[gbrain](gbrain.md).

```yaml
  - id: fix
    type: claude-agent
    agent_id: bugfixer
    github_repositories: [acme/backend]
    input_mapping: {task: task, sentry_issue: issue}
    output_mapping: {pr_url: pr_url, summary: fix_summary}
    ignore_errors: true
    routes:
      - {when: pr_url, next: review}
      - {next: report_no_fix}

  - id: review
    type: human_approval
    notify:
      url: https://slack.com/api/chat.postMessage
      auth: {type: bearer, token: "{slack_bot_token}"}
      payload:
        channel: "{slack_approvals_channel}"
        text: "... PR: {pr_url} Approve: {approve_url} Reject: {reject_url}"
    routes:
      - {when: approved, next: link_pr}
      - {next: report_rejected}

  - id: link_pr
    type: sentry
    when: approved
    operation: link_pr
    pr_url: "{pr_url}"
    status: resolvedInNextRelease
```

**Tested** (`test_sentry_autofix.py`): approved, the agent receives exactly
`task` and `issue`, the Slack message carries the PR and the approve link, and
only after approval is the PR commented and the issue set to
`resolvedInNextRelease`; rejected, the reason is commented and the issue is
not touched; an agent failure is commented without asking anyone.

## Fix failed builds on main

[`failed-build-fix.yaml`](https://github.com/comtihon/ai-agents-carrier/blob/main/examples/workflows/failed-build-fix.yaml)

**Problem.** A red main blocks everyone; the cause is often a small test or
dependency break that an agent can fix from the logs.

**Flow.**

- `trigger` (`http`): GitHub's `workflow_run` webhook, verified with
  `X-Hub-Signature-256` and `WEBHOOK_SECRET`.
- `only_failures` (`switch`): continue only for `completed` + `failure` on
  `main`; anything else ends the run.
- `failed_jobs` (`data_source` `github.list_failed_jobs`): the failed jobs and
  their failed steps, through the authenticated `github` data source.
- `task` (`python`): the task text, with run, commit and failed steps.
- `fix` (`claude-agent` `build-fixer`): reads the logs, pushes a fix, opens a
  PR; returns `pr_url` and `root_cause`.
- `announce_fix` or `announce_no_fix` (`slack`): the PR link, or why there is
  none.

**Configure.** A webhook on the repository (event "Workflow runs", secret =
`WEBHOOK_SECRET`); the `github` data source with `GITHUB_READ_TOKEN` bound to
`api.github.com` in `SECRET_HOST_BINDINGS`; the `build-fixer` agent;
`SLACK_BOT_TOKEN` and your channel. An `http_call` step cannot carry a token,
which is why the GitHub read goes through a data source.

With the carrier GitHub App integration, a `github_trigger` step replaces the
`http` trigger and its webhook.

```yaml
  - id: only_failures
    type: switch
    routes:
      - when: >-
          build.get('action') == 'completed'
          and build.get('workflow_run', {}).get('conclusion') == 'failure'
          and build.get('workflow_run', {}).get('head_branch') == 'main'
        next: failed_jobs
      - next: END

  - id: failed_jobs
    type: data_source
    source: github
    operation: list_failed_jobs
    params:
      owner: "{build.repository.owner.login}"
      repo: "{build.repository.name}"
      run_id: "{build.workflow_run.id}"
    result_mode: ram
    output_key: failed_jobs
```

**Tested** (`test_failed_build_fix.py`): a failed main build reads the jobs
API with the bound token, keeps only the failed job and step, hands the agent
a task naming them, and posts the PR; a green build, another branch and an
unfinished run end after the switch with no API call, agent or message; an
agent that gives up is announced with its reason.

## Jira ticket to pull request

[`jira-ticket-to-pr.yaml`](https://github.com/comtihon/ai-agents-carrier/blob/main/examples/workflows/jira-ticket-to-pr.yaml)

**Problem.** Small, well-described tickets wait days for someone to pick them
up.

**Flow.**

- `schedule` (`cron`): every 15 minutes, 07:00 to 18:59 Berlin time, Monday
  to Friday.
- `search` (`mcp` `jira_search`): tickets in "Ready for AI", oldest first.
- `pick` (`python`): parses the tool's JSON text, takes the oldest ticket.
- `anything_to_do` (`switch`): none found ends the run.
- `claim` (`mcp` `jira_transition_issue`): moves it to In Progress, so the next
  poll skips it.
- `task` (`python`) and `implement` (`claude-agent` `implementer`): implement
  and open a PR.
    - PR: `comment_pr` (`jira_add_comment`) and `to_review` (to In Review).
    - no PR: `comment_blocked` with the agent's reason and `back_to_todo`.

**Configure.** A Jira MCP server such as mcp-atlassian
([MCP integrations](mcp-integrations.md)) providing `jira_search`,
`jira_add_comment` and `jira_transition_issue`; your project key, status name
and transition ids; the `implementer` agent with access to your repositories.
MCP `tool_input` values are always sent as strings.

```yaml
  - id: search
    type: mcp
    tool: jira_search
    tool_input:
      jql: 'project = APP AND status = "Ready for AI" ORDER BY created ASC'
      fields: "summary,description,priority,labels"
    output_key: search_result

  - id: claim
    type: mcp
    tool: jira_transition_issue
    tool_input:
      issue_key: "{ticket.key}"
      transition_id: "21"              # -> In Progress
```

**Tested** (`test_jira_ticket_to_pr.py`): the oldest ticket is claimed,
implemented, commented with the PR and moved to review, with the exact tool
inputs checked; an empty queue touches neither Jira nor an agent; a ticket the
agent cannot do is commented with its question and moved back to To Do.

## Daily merged-PR digest

[`daily-digest.yaml`](https://github.com/comtihon/ai-agents-carrier/blob/main/examples/workflows/daily-digest.yaml)

**Problem.** Nobody reads every merged PR; a short digest each morning keeps
the team in the loop.

**Flow.**

- `schedule` (`cron`): 09:00 Berlin time, Monday to Friday.
- `window` (`python`): since yesterday, or since Friday on a Monday; builds
  the GitHub search query.
- `merged_prs` (`data_source` `github.search_pull_requests`): the result is a
  stream, not a value in state.
- `digest` (`llm` with `stream: merged_prs`, `sample_records: 100`): the model
  gets the records, grouped into a digest. If GitHub could not be read, the
  error is in the prompt and the digest says so.
- `post` (`slack`): to the team channel.

**Configure.** The `github` data source; your repository in the query; the
channel id; the backend LLM.

```yaml
  - id: digest
    type: llm
    stream: merged_prs
    sample_records: 100
    user_template: |
      Pull requests merged since {window.since}:
      {merged_prs.error}
    output_key: digest
```

**Tested** (`test_daily_digest.py`): on a Wednesday and on a Monday the search
covers the right dates, the LLM prompt holds every merged PR, and the digest
is posted as written; when GitHub answers 503, the prompt carries the error
and the run still posts.

## Parallel incident triage

[`parallel-triage.yaml`](https://github.com/comtihon/ai-agents-carrier/blob/main/examples/workflows/parallel-triage.yaml)
and its child
[`incident-war-room.yaml`](https://github.com/comtihon/ai-agents-carrier/blob/main/examples/workflows/incident-war-room.yaml)

**Problem.** The first minutes of an incident go to the same questions: how
bad, which service, whose. Carrier answers them at once and asks a person
before opening a war room.

**Flow.**

- `trigger` (`http`): the alerting system's webhook (HMAC with
  `WEBHOOK_SECRET`, or `auth_mode: bearer`).
- `fan_out` (`parallel`) starts three branches at once:
    - `classify` (`llm`): high, medium or low.
    - `extract` (`python`): title, service, link, start time.
    - `owner_lookup` (`http_call`): the service's owner in the catalog;
      a 404 is kept, not fatal.
- `triaged` (`join`), then `assemble` (`python`): one `triage` record, with
  defaults for an unknown owner or an off-format severity.
- `route` (`switch`): high goes to `confirm_escalation`; anything else to
  `summary`.
- `confirm_escalation` (`human_approval`, Slack message):
    - approved: `war_room` (`workflow`) starts `incident-war-room` with the
      incident as its request; that run writes a brief (`llm`) and posts it to
      the war-room channel (`slack`).
    - rejected: straight to `summary`.
- `summary` (`slack`): severity, owner, link, and the war-room run id when
  there is one.

**Configure.** The alerting webhook; your catalog URL (internal hosts need
`EGRESS_ALLOWED_INTERNAL_HOSTS`); `SLACK_BOT_TOKEN`,
`SLACK_APPROVALS_CHANNEL`, `BASE_URL`; channel ids; both workflows installed.

```yaml
  - id: fan_out
    type: parallel
    targets: [classify, extract, owner_lookup]
  # ... each branch ends with `next: triaged`
  - id: triaged
    type: join

  - id: war_room
    type: workflow
    when: approved
    workflow_id: incident-war-room
    input_template: |
      {triage.severity} incident: {triage.title}
      Service: {triage.service} (owner {triage.owner.team}, {triage.owner.slack})
    output_key: war_room
```

A child run receives only its `request`, so everything it needs goes into
`input_template`. The parent does not wait for it.

**Tested** (`test_parallel_triage.py`): a high-severity incident runs the three
branches, joins them into one record, asks in Slack, and after approval starts
the war-room run, which completes and posts its brief; a rejection posts only
the summary; low severity skips the approval; an unknown service and a vague
model answer fall back to "unassigned" and "medium".
