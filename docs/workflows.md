# Workflows

A workflow is a list of steps (nodes) that carrier compiles into a
graph. Each run of a workflow has its own state: a dictionary that every step
reads from and writes to. This page explains how a workflow is shaped and how
its steps connect. The [node reference](nodes.md) describes every step type
field by field.

## Where workflows live

Workflows are stored by the workflow backend. By default that is YAML files in
`graphs/` (the path set by `GRAPH_DEFINITIONS_PATH`); MongoDB can be configured
instead. You manage them through the REST API
(`GET/POST/PUT/DELETE /api/v1/workflows`), the workflow editor in carrier-bridge,
the chat assistant or the management MCP server. All of them save the same
definition.

## Workflow YAML shape

```yaml
id: triage-sentry-issues          # required, unique
name: Triage Sentry issues         # optional; defaults to the id in title case
description: "Fix new backend errors and link the PR on the issue."
enabled: true                      # false: no trigger and no manual start runs it
use_meta_llm: true                 # quality gate after every agent step
use_storage: false                 # true: `storage` steps may keep values between runs
brain_access: none                 # none | read | write — gbrain ceiling for agent steps
brain_write_prefixes: []           # extra gbrain slug prefixes agents may write under
steps:
  - id: trigger
    type: sentry_trigger
  - id: fix
    type: claude-agent
    agent_id: bugfixer
    output_mapping: {pr_url: pr_url}
```

| Key | Default | Meaning |
|---|---|---|
| `id` | — | Workflow id. Also the path of its webhook (`/api/v1/webhooks/{id}`). |
| `name` | id in title case | Display name. |
| `description` | `""` | Free text. |
| `steps` | `[]` | The nodes, in order. See [How steps connect](#how-steps-connect). |
| `on_finish` | `[]` | Clean-up steps run once when a run ends, whatever the outcome. See [`on_finish`](#on_finish-clean-up-when-a-run-ends). |
| `enabled` | `true` | A disabled workflow keeps its triggers registered but starts no run, from any trigger or by hand. |
| `use_meta_llm` | `true` | Run the meta-LLM quality gate after each agent step. See [agent steps](nodes.md#agent). |
| `fail_on_quota` | `true` | Fail the run when an agent or the meta-LLM is out of quota or credits; `false` parks it in the runtime's queue until the quota is back. See [usage limits](#usage-limits-and-credits-fail_on_quota). |
| `max_concurrency` | — | Most runs of this workflow at once; more wait their turn and never fail. See [concurrency limits](agents.md#concurrency-limits). |
| `use_storage` | `false` | Allow `storage` steps. A `storage` step in a workflow with this off fails. |
| `brain_access` | `none` | `none`, `read` or `write`. Each agent step gets the lower of this and the agent's own level. Unknown values count as `none`. See [Shared memory (gbrain)](gbrain.md). |
| `brain_write_prefixes` | `[]` | Extra gbrain slug prefixes (for example `kb/initiatives/`) the workflow's agents may write under. Only prefixes in the operator allowlist `GBRAIN_WRITE_PREFIXES_ALLOWED` take effect, and only for agents whose effective level is `write`. |
| `visibility`, `team_id` | private to the creator | Who can see and run the workflow. See [Access control](access-control.md). |
| `ui` | `{}` | Editor layout (node positions). Ignored by the engine. |

A workflow has no separate trigger list. A trigger is a step: put a `cron`,
`http`, `pubsub` or `sentry_trigger` step first. Every workflow can also be
started by hand (`POST /api/v1/workflows/runs` with `workflow_id` and
`user_request`, or from the UI).

### Run status and outcome

`GET /api/v1/workflows/runs/{id}` (and the run list) answers per run:

| field | values |
|---|---|
| `status` | `running`, `waiting_approval`, `waiting_agent`, `waiting_quota`, `completed`, `failed`, `cancelled`, `rejected` |
| `outcome` | `succeeded` (completed, no failed step), `completed_with_errors` (succeeded too, but at least one step failed and its failure is ignored), `failed`, `cancelled`, `rejected`; `null` while the run is not finished |
| `failed_steps` | ids of the steps whose status is `failed` |

One rule decides, for the status, filters, [statistics](statistics.md) and
[autoclean](autoclean.md) alike:

- A failure that is ignored (`ignore_errors: true` on the step) never fails the
  run, also not the last step's. The run is `completed`,
  with the outcome `completed_with_errors`.
- Any other failed step fails the run, whatever else succeeded. If a `join` or
  `proceed_or` let the other branches go on, the steps after it still run, and
  the run ends `failed` with an error that names the failed steps.

Only the last result of a step counts: one that failed and worked when it ran
again has not failed. A run somebody cancelled or rejected stays `cancelled` or
`rejected`.

Each entry of `steps` has `status`: `pending` (never reached), `running`,
`waiting_clarification`, `waiting_approval`, `finished`, `skipped`, `failed`,
plus `error` (failed steps) and `status_reason`: why a step failed (its
error) or was skipped (`skipped: when 'x' was falsy`); `null` for a clean
finish. A step that ran but stored nothing is never `finished` with a hidden
failure: an error that `ignore_errors` lets the run go on after marks it
`failed`, too.

A step without `output_key` stores its result under its step id (as `sentry`,
`http_call`, `pubsub_publish` and `slack` document); that key is now always
declared in the run state, so the step's output is kept and later steps can
read `{step_id.…}` (it used to be dropped, leaving a `null` output).

### Common step fields

Every step has an `id` and a `type`. These fields are read for every step type:

| Field | Meaning |
|---|---|
| `id` | Unique step id. Used in routes, in `next`, and as the default output key of most steps. |
| `type` | The node type. See the [node reference](nodes.md). |
| `name`, `description` | Display only. |
| `when` | Skip guard: the step runs only if `state[when]` is truthy. See [Skipping a step](#skipping-a-step-when). |
| `next` | The step to go to after this one. See [How steps connect](#how-steps-connect). |
| `routes` | Conditional edges. See [Routing](#routing-routes-and-switch). |
| `output_key` | Where the step writes its result in state. The default depends on the type; see each node. |
| `max_loops` | How many times this step may run in one run. Default 10. See [Loops](#loops-and-the-loop-guard). |

## How steps connect

The first step in `steps` is the entry point. After that, each step's outgoing
edge is, in order of precedence:

1. `targets` — for a `parallel` step: start all listed steps at once.
2. `routes` — a list of conditional edges (see below).
3. `next` — one step id. Any value that is not a step id (for example `END`)
   ends the run.
4. Nothing declared — fall through to the next step in the list, or end the run
   after the last step.

On save, carrier writes every fall-through edge down as an explicit `next`
(or `next: END` for the last step), so array position stops mattering. `GET /api/v1/workflows/{id}/graph` lists the edges that came from step
order (`implicit_edges`), so you can spot a fall-through you did not mean.

```yaml
steps:
  - {id: plan, type: llm, user_template: "{request}", output_key: plan}
  - {id: review, type: human_approval, next: implement}
  - {id: implement, type: claude-agent, agent_id: engineer, output_key: result}
```

## Routing: `routes` and `switch`

`routes` is a list of `{when, next, wait_seconds}` entries. They are checked in
order and the first match wins:

```yaml
routes:
  - when: "score > 4 and status != 'skip'"   # Python expression over state
    next: high_priority
  - when: approved                            # a state key: truthy or not
    next: standard_path
  - when: "!approved"                         # negation of a state key
    next: rework
    wait_seconds: 60                          # pause before the next step runs
  - next: low_priority                        # no `when` (or when: null) = default
```

- **Who may have more than one route.** `switch`, `langgraph-agent`,
  `claude-agent` and `human_approval`. Any other step may have at most one
  route; use a `switch` after it to branch.
- **Condition syntax.** A Python expression with the state keys as variables
  and the usual functions (`len`, `str`, `int`, `any`, `all`, `sorted`,
  `isinstance`, ...) and methods of strings, lists and dicts. `&&`, `||`, `===`
  and `!==` are read as Python's. Fields are read with `issue['level']`, not
  `issue.level`. What is not supported (attributes, lambdas, f-strings, imports,
  other functions) is an error when the workflow is saved. If a valid
  expression cannot be evaluated (for example it names a key that is not in
  state yet), carrier falls back to a plain key lookup with optional `!`.
- **No match.** If no route matches and there is no default route, the run
  fails with an error that lists the conditions checked. Always add a default.
- **`wait_seconds`** sleeps after the route is chosen and before the next step
  runs, capped at 3600 seconds. The UI shows the pause. Useful on retry
  back-edges.
- **Agent steps** evaluate their routes after `output_mapping` has been merged
  into state, so a route can test a field the agent returned.

A `switch` step does nothing except route. Use it when the decision does not
belong to the previous step. `proceed_or` and `join` are the two fan-in nodes;
see [Control flow](nodes.md#control-flow).

## Skipping a step: `when`

`when` on a step (not on a route) is a skip guard. It is a **state key**, not an
expression: the step runs only if `state[when]` is truthy. A skipped step writes
nothing, shows as `skipped`, and the run continues along the step's normal edge.

```yaml
- id: implement
  type: execute
  when: approved          # runs only after the approval said yes
```

To skip on a condition, compute a flag first (for example in a `python` step)
or branch with a `switch`.

## State and templating

Each run starts with `request` (the text the run was started with) plus what
its trigger adds (`trigger_payload`, `trigger_info`). Each step then adds keys:
its `output_key`, or the keys of an agent's `output_mapping`.

Most string fields are templates. `{key}` is replaced with `state[key]`:

| Syntax | Reads |
|---|---|
| `{plan}` | `state["plan"]` |
| `{event.order_id}` or `{event[order_id]}` | a key inside a dict |
| `{rows[0]}` | a list element |
| `{env.NAME}` | an environment variable, only if `NAME` is in `TEMPLATE_ENV_ALLOWLIST` and does not look like a secret |

Rules worth knowing:

- A missing key renders as an empty string. So does a name starting with `_`
  and any attribute access on something that is not a dict.
- A dict or list renders as its Python representation, not JSON. To pass
  structured data into a request body or data source params, make the whole
  value one placeholder (`body: {items: "{rows}"}`): fields that are exactly
  `"{key}"` and point at a list or dict pass the object itself.
- Write literal braces as `{{` and `}}`. A template with unbalanced braces is
  left unchanged, so none of its placeholders are filled. This bites prompts
  that contain JSON examples.
- A data source result is a reference to a stream, not data. `{key}` renders a
  one-line summary of it and `{key[items]}` the record count. Read the records
  with a `python` step (`stream: key`) or an `llm` step. See
  [`data_source`](nodes.md#data_source).

**Where step outputs are kept.** Every step's output is also written to the
stream store under the run's folder (`runs/<run_id>/<step_id>.md`). Large values
are replaced in state by a small reference, and the engine resolves the
references a step needs before it runs. Templates, `when`, route conditions and
`python` code all see plain values, so you do not need to do anything about it.

## Failure handling

A step that fails fails the run, unless it says `ignore_errors: true`. Steps fail
in one of three ways. Which one applies is listed per node in the
[node reference](nodes.md).

1. **The step raises.** The run fails at once and the step is marked `failed`.
   Examples: an `http_call` that gets an HTTP 4xx/5xx, a `sentry` call that
   fails, a router with no matching route.
2. **The step records a failure.** It writes the error under its output key and
   the run fails at this step, with that error; no later step starts. Examples:
   `llm`, `python`, `data_source`, `workflow`, an `http_call` that gets no
   answer, `mcp`, `execute`, `storage`, `slack`, `pubsub_publish`,
   `combined_datasource` and agent steps.
3. **The step fails and the run goes on**, because its author chose that with
   `ignore_errors: true`. It writes `{"error": "..."}` under its output key and
   the next step runs normally. A later step or route can check for it.

`ignore_errors: true` turns case 1 or 2 into case 3 on the steps that support
it: `llm`, `python`, `data_source`, `workflow`, `http_call`, `slack`,
`pubsub_publish`, `sentry`, `github`, `git`, `gbrain_call`, `gbrain_maintenance` and
agent steps. The step is still marked `failed`, and the run succeeds with
`outcome: completed_with_errors` (see
[Run status and outcome](#run-status-and-outcome)). With `retry`, the step is
tried again first; only the last error is ignored. `execute` has a switch for
case 1 instead of 2, `stop_on_failure`.

```yaml
- id: rows
  type: data_source
  source: crm
  operation: list
  ignore_errors: true               # the report says what is missing
- id: report
  type: llm
  stream: rows
  user_template: "Write the report. Error, if the rows could not be read: {rows.error}"
```

A `join` or `proceed_or` right after a step of case 2 decides itself whether the
steps after it run although the branch failed. The run ends `failed` all the
same. A route from the step back to itself tries it again.

Any step can have `retry: {max_attempts: 3, initial_seconds: 5, max_seconds: 300}`
(5 and 300 are the defaults). It repeats the step after an error that may pass by
itself, such as a service that cannot be reached, with a delay that doubles each
time. For every other failure, route back to the step (with `wait_seconds` if you
want a delay); the loop guard bounds it. There is no generic per-step timeout.
Agent steps have no wall-clock limit; bound long work inside the agent's task.

A failed run can be retried (`POST /api/v1/workflows/runs/{id}/retry`) or
restarted from a chosen step (`POST /api/v1/workflows/runs/{id}/restart-from-step`).
A retry goes on at the step the run stopped at. If the run came to its end past
a failed branch, a retry runs only the failed steps again, up to the `join` or
`proceed_or` that went on without them; the steps after it do not run a second
time. To give them the new result, restart from the failed step. A step that
failed stays failed when the run is restarted from a later one; once that run has
come to its end, a retry goes from the failed step up to the steps that ran since
the restart.

#### Upgrading: steps that went on after an error {#upgrade-step-errors}

Earlier versions let the run go on after an error of these steps, with
`{"error": "..."}` as their result, although nobody had chosen that: `llm`,
`data_source`, `workflow`, `python` without `fail_on_error: true`, and an
`http_call` that got no answer. **Now they fail the run**, like every other step.
Carrier does not change stored workflows. In yours, look at each step of these types in `steps`:

- Is the run to go on without the result? Set `ignore_errors: true`; then it
  behaves as before, except that the step is shown as `failed` and the run as
  `completed_with_errors`. Signs of it: a later step or a route reads
  `<output_key>.error` or checks the type of the result, or the step is a
  notification nothing depends on. (`on_finish` runs either way.)
- Otherwise leave it: what used to be a completed run with a hole in it now
  fails and says why.
- `python` with `fail_on_error: true` needs no change, and the field can go. With
  `fail_on_error: false` written down, the run goes on as before.

`carrier check` prints a notice for each step that reads `<output_key>.error` of
such a step without the option. It does not look into scripts of the script
library, and does not see other ways to check for an error.

### `on_finish`: clean-up when a run ends

A workflow may list steps that run **once, when a run reaches a terminal
status**: `completed`, `failed` (a step raised, the graph halted after a
failed step, or a user terminated the run), `cancelled` or `rejected`. Use
them to release what the run claimed at its start (a label, a lock) and to
say why it stopped. They see the run's final state plus:

| Key | Value |
|---|---|
| `run_status` | `completed`, `failed`, `cancelled` or `rejected` |
| `run_error` | the run's error, `""` when there is none |
| `failed_step` | the step that failed, `""` when none did |
| `run_id`, `workflow_id` | the run and its workflow |

Each step may have a `when`: a condition like a route's (a state key, `!key`
or a Python expression; a key that is not set reads as `None`). Without one
the step always runs. Every step runs even when an earlier one failed; a
failure is logged and recorded but never changes the run's status. Allowed
step types: `github`, `sentry`, `slack` (its actions never wait), `http_call`, `pubsub_publish`, `python`,
`storage` (nothing that waits for a person or an agent: the run is over).
Ids share the namespace of `steps`. Through the management MCP, set them with
`on_finish_json` on `create_workflow` / `update_workflow`; `get_workflow`
returns them. What ran is recorded in the run's state
under `_on_finish` (`{status, steps: {<id>: {status, error?}}}`), which is
also what keeps the steps from running twice. It is stored before the first
step starts, so each runs at most once: after a crash in between, they are not
repeated.

#### Example: `fix-pull-requests` {#on_finish-dependabot}

[`fix-pull-requests.yaml`](https://github.com/comtihon/ai-agents-carrier/blob/main/crates/integrations/packs/github/fix-pull-requests.yaml)
is a complete definition, shipped with the
[GitHub integration](github-setup.md#set-up-default-workflows). It claims a pull request with the label
`carrier-fixing`, which its routing rule excludes, and always gives it back in
`on_finish`: without that, a failed run would leave the label and nobody would
process the pull request again
([stale claims](github.md#stale-claims) are the safety net for crashes).
[Dependabot, from zero](github-setup.md#dependabot-from-zero) sets up
everything around it, the merge included.

| Step | What it decides |
|---|---|
| `check_open`, `unapprove`, `claim` | A closed pull request ends the run before it is labelled. An approval of an earlier run is removed first: it says nothing about what this run is going to push, and GitHub reports a label only when it was not there before. |
| `sync_first` | `sync_branch` before any agent. Files in conflict go to `repair`; a branch carrier must not write to goes to a person. |
| `before` | `check_mergeable` waits for the checks and fixes the head QA will see. |
| `retry_checks`, `retry_again` | The checks are red, or the agents did not get them green. If they failed before a step of the project ran, in the checkout or because the runner was lost, they [run again](github.md#infrastructure), at most three times with time in between, and only then a person is asked. |
| `check_base`, `fix_base` | The checks are red. If they fail on the base branch, too, no agent starts: this pull request [waits](github.md#broken-base) with the label `carrier-waiting` for one that repairs the base branch. If the base branch moved on meanwhile, it goes back to `sync_first` instead. What the coder reports in `outside_change` leads there as well. The [update of a fork](github-setup.md#forks) goes on instead, and a repair never leads to another. |
| `validate` | QA alone: a green update, major ones included, needs no coder unless QA finds a problem. |
| `repair` | Coder and QA, for a red update, a conflict or what `validate` found. |
| `check_moved`, `moved_on` | The agents did not agree, and a person is next. If the base branch moved on meanwhile and the pull request conflicts with it or its checks are red, the work goes [back to `sync_first`](github.md#own-workflow-6) with new review rounds, at most twice. |
| `check_workflow`, `workflow_guard`, `commit_workflow` | The coder needs a change in `.github/workflows`, which no agent may push. Rules check the edits it proposed, then the agent `workflow-guard`, then carrier commits them and starts over with `sync_first`, so that CI and QA see the complete update. When the edits do not fit, or the guard says with `handback_to: ["coder"]` that better ones would pass, the coder gets the reason and proposes them again, at most twice; the new ones are checked and reviewed like the first. When a workflow file is in conflict, the edits may also update one that only the base branch has, to the version the pull request brings. Any other no ends with a comment that has the edits, for a person. |
| `final`, `decide` | `check_mergeable` again. Approved is only the commit QA passed on, without conflicts and without red checks. Another head, or a conflict that came up meanwhile, goes back to `sync_first`; a base branch that merely moved does not, which would cost another validation, unless both sides changed workflow files (`workflows_outdated`). |
| `release`, `approve` | The claim goes first: merge rules refuse pull requests that carry it. |

QA's answer is the `verdict` of the latest validation job, never a text such as
"QA: PASS" in a summary:

```yaml
routes:
  - when: >-
      approved and
      [j for j in work['jobs'].values() if j['category'] == 'validation'][-1]['status'] == 'finished' and
      [j for j in work['jobs'].values() if j['category'] == 'validation'][-1]['output']['verdict'] == 'pass'
    next: final
```

and the part that must run whatever happens:

```yaml
on_finish:
  - {id: release_claim, type: github, operation: remove_labels, labels: [carrier-fixing], ignore_errors: true}
  - id: explain
    type: github
    operation: comment
    text: "carrier stopped on this pull request ({run_status}): {run_error}"
    when: run_status != "completed" and not _pr_closed_cancel
    ignore_errors: true
```

The same idea without the operations above, only claim, one `dynamic` step and
release. It approves whatever the agents call done, without looking at the head,
conflicts or checks, so use it as a pattern for `output_mapping` and
`on_finish`, not for approving updates:

```yaml
id: dependabot-fix
steps:
  - {id: trigger, type: github_trigger}
  - id: check_open                     # guard first: skip if already merged/closed
    type: github                       # (avoids adding carrier-fixing to a dead PR)
    operation: check_pr_open
  - id: claim                          # the gate skips PRs carrying the label
    type: github
    operation: add_labels
    labels: [carrier-fixing]
  - id: fix
    type: dynamic
    automation: bypass
    agent_pool:
      - {agent_id: coder, categories: [execution]}
      - {agent_id: tester, categories: [validation]}
    output_mapping: {approved: approved, needs_human: needs_human, needs_human_question: needs_human_question}
    routes:
      - when: needs_human
        next: post_question            # coder ⇄ validator loop exhausted → ask a human
      - when: null                     # default route: a dynamic step with `routes`
        next: release_on_approve       # ignores `next`, so spell the default out
  - id: post_question                  # only reached when needs_human is true
    type: github
    operation: comment
    text: "carrier needs a human decision on this PR:\n\n{needs_human_question}"
    next: label_needs_human
  - id: label_needs_human
    type: github
    operation: add_labels
    labels: [carrier-needs-human]
  - id: release_on_approve             # merge workflows refuse PRs still carrying
    type: github                       # carrier-fixing, even when approved
    operation: remove_labels
    labels: [carrier-fixing]
    when: approved
  - id: approve                        # only a label: the shipped merge workflow asks for
    type: github                       # `operation: approve`, which names the commit
    operation: add_labels
    labels: [carrier-approved]
    when: approved
on_finish:
  - id: release_claim                  # failed, cancelled, rejected or not approved:
    type: github                       # give the PR back, so the next event or the
    operation: remove_labels           # reconciler can pick it up again
    labels: [carrier-fixing]
    when: run_status != "completed" or not approved
    ignore_errors: true
  - id: explain
    type: github
    operation: comment
    text: "carrier stopped on this PR ({run_status}): {run_error}"
    when: (run_status != "completed" or not approved) and not needs_human and not _pr_closed_cancel
    ignore_errors: true
```

The `check_pr_open` step ends the run as `cancelled`
(without posting the `explain` comment) when the PR was merged or closed before
the agent begins.  Placing it **before** `claim` means carrier never adds the
`carrier-fixing` label to a PR that is already gone.

Carrier automatically skips `github: comment` on_finish steps when
`_pr_closed_cancel` is set, so deployed definitions do not need to change
their `explain` step's `when` condition.  The flag is still provided in state
for workflows that want explicit control:

```
(run_status != "completed" or not approved) and not _pr_closed_cancel
```

Limits of the automatic comment skip: only `github` `comment` on_finish steps
are skipped.  Other step types that can post to the PR (`python`, `http_call`,
`sentry`, `pubsub`) are not recognised, since carrier cannot tell what they
do; give those `when: not _pr_closed_cancel` yourself.

`check_pr_open` fails open: when GitHub cannot be reached the step logs a
warning and passes (result `{state: "unknown", checked: false}`), the same as
the `github_trigger` guard.  Only a PR positively known to be closed/merged
cancels the run.

A run keeps a copy of the definition it started with, so `on_finish` also runs
after a restart, on another replica and when the workflow was changed or
deleted meanwhile. Only a run without that copy whose workflow is gone ends
without `on_finish`; remove its claim label by hand.

Together with the [trigger reconciler](github.md#reconcile-self-healing-of-failed-runs)
this makes a failed run retry by itself: `on_finish` gives the pull request
back, the reconciler starts the workflow again. With `restart_on_conflict` in the
routing rule it also does so when a pull request gets a conflict after its run
[completed](github.md#restart-on-conflict).

#### Dynamic steps: `output_mapping`, routes and run visibility

A `type: dynamic` step stores its whole result under `output_key` (default the
step id). `output_mapping` (`{result key: state key}`) additionally lifts
single keys to top-level state, where routes and `on_finish` conditions can
read them. The result keys are `approved` (true only when the step completed
and did not end in `needs_human`), `needs_human` (always a boolean),
`needs_human_question`, `status`, `summary`, `error` and `jobs`. Mapped state
keys are declared automatically. A dynamic step may have several `routes`;
as on `switch` and agent steps, the first matching `when` wins, `next` is not
consulted once `routes` exist, so end the list with a `when: null` default,
otherwise no match is an error.

A `needs_human` outcome ends the step cleanly, so the run itself finishes as
`completed`. To make it visible in the run's state, the UI and the API, map
`needs_human` (and `needs_human_question`) to top-level keys as above: they are
part of the run's state next to `approved`.

#### What a job returns, and asking for help

A job's agent is told its category's fields (`summary`, `branch`, `head_sha`,
`artifacts`, `delegate` for execution jobs; `verdict`, `feedback`,
`handback_to`, `summary` for validation jobs). Only a validation job's
`verdict` is required; the rest are returned when they apply. A non-empty
`delegate` means the job is blocked and raises a `needs_help` situation,
except a placeholder (`none`, `n/a`, …) and a hand-off: an execution or
integration job that reported `head_sha` and addresses a job that depends on
it, by job id or by the id of the agent that runs it (e.g. "review should rerun
the tests", "ai-qa: verify CI") is finished, and its text becomes a
note for those downstream jobs.

A job whose agent reports `needs_human` (a failure only a person can fix: a
missing permission or credential, a decision that is not the agent's) is not
retried and does not go to the meta-agent: in every automation mode the step
ends with `needs_human`, and the agent's reason becomes
`needs_human_question`. A retry would hit the same wall, and a workaround the
meta-agent might pick (leave the change out, pin an older version) would hide
what is needed. A workflow that labels the PR on `needs_human` (e.g.
`carrier-needs-human`) hands it to a person this way.

An agent that reports it without a reason, and explains nothing in `delegate` or `summary`
either, is asked again for one, within `limits.max_retries`. If it stays silent, the question
has its last result instead.

#### Validator handback and exhaustion in every mode

The coder ⇄ validator handback is deterministic in all automation modes: a
validator's `verdict: fail` rewinds the execution jobs it names in
`handback_to` (default: those it depends on) and re-runs the validator, without
asking the meta-agent or a human, for at most `max_review_rounds` rounds per
coder. A rework that pushed no new commit goes to the validator all the same,
with what the coder says about it: the objection may have been wrong, or a check
that failed may pass now. Only the exhaustion situations (rounds used up, no
coder to hand back to) differ by
mode: `bypass` ends the step with `needs_human`; `ask` and `plan` raise a
`failure` situation, so the run waits on the meta-agent decision and, per the
mode, its approval.

When several validators look at the same work, a `fail` waits until the others
have answered. Then the coder gets the feedback of all of them at once, and that
counts as one round. A validator that is out of quota is awaited as well: the step
waits like it does for a coder, and goes on when the quota is back. Nobody waits
for a validator that waits for an answer or failed for good; it looks at the
reworked code like the others.
Without a coder to hand back to, `needs_human_question` holds what all of them
found, and `jobs` their verdicts, so that a route can send both on:

```yaml
routes:
  - when: >-
      any((j.get('output') or {}).get('verdict') == 'fail'
      for j in work['jobs'].values() if j['category'] == 'validation')
    next: repair
```

### Usage limits and credits: `fail_on_quota`

Agents on subscription runtimes (Codex on a ChatGPT plan, Claude Code on a
Claude plan) stop when the plan's window is used up; API accounts stop when
they run out of credits. The same goes for the meta-LLM's account. What a run
does then is the workflow's choice:

```yaml
id: nightly-dependabot
fail_on_quota: false   # default true
steps: [...]
```

* **`fail_on_quota: true`** (default): the run fails as soon as a step's
  runtime hits its usage limit or runs out of credits, with an error that says
  so. It also fails at once when it reaches a step whose runtime is already
  out of quota, without asking it.
* **`fail_on_quota: false`**: the run waits for the quota instead, without
  holding anything: it is **parked** (status `waiting_quota`) in the runtime's
  queue. No process or task waits for it; it is a queue entry in MongoDB and
  the run's checkpoint, so restarts and redeploys do not matter.

**The runtime's lock and queue.** A limit locks the runtime: the agent, or
what its quota belongs to (the runner agent it runs on, its runtime pool), or
the meta-LLM's account (`llm:<provider>`). The lock lasts until the reset the
runtime reported plus `USAGE_LIMIT_RESUME_MARGIN_SECONDS`; when it gave no
reset time (or the account is out of credits) until `QUOTA_RETRY_SECONDS`
(default one hour) from now. The lock lists the runs waiting for it, in the
order they first waited.

When the quota is back, **every waiting run is released at once**, first come
first served. The quota does not decide how many run at a time: the runtime's
[concurrency limit](agents.md#concurrency-limits) does. Released runs take
their places in its queue by when they first waited, so the run that waited
longest gets the first free slot. Without a limit they all start, in that
order. Each resumed step runs again with a note: it was resumed after a usage
limit, should continue where it left off and check the branch / PR state
first, since an earlier attempt may have pushed.

"Back" means:

* **the reset time the runtime gave has passed:** everyone goes at once;
* **the owner added credits** (`POST /api/v1/quota-locks/resume`,
  `{"key": "llm:openai"}`): everyone goes at once;
* **no reset time** (out of credits, or a limit without a time): every
  `QUOTA_RETRY_SECONDS` one run (the one that waited longest) tries first, so a
  failed try does not start them all. If it gets through (its agent answers,
  or stops to ask a human), the rest follow at once; if not, it goes back to
  its place and the lock is renewed.

A released run that is still out of quota parks again at its old place, and
the lock is renewed (the next reset, or another retry interval). A run that is
terminated while it waits leaves the queue. `GET /api/v1/quota-locks` lists
every lock and who waits for it.

Recognised (in the error text of the attempt, whatever the runtime; the ACP
adapters' structured signals first, see [ACP usage limits](acp-agents.md#usage-limits)):

| Message | Read as |
|---|---|
| `You’ve hit your usage limit … try again at 4:42 PM.` (Codex) | clock time, next occurrence, in the runtime's time zone |
| `Claude AI usage limit reached\|1766246400` | unix timestamp |
| `5-hour limit reached ∙ resets 5pm`, `… resets at 3:00 PM (Europe/Berlin)` | clock time; a zone in parentheses (or `CET`, `UTC+2`) wins |
| `… resets at 2026-12-20T18:30:00Z`, `try again in 2 hours` | ISO time, relative time |
| HTTP `429` with `Retry-After: 120` | seconds |
| `rate limit`, `quota exceeded`, `429` without a time | no reset time: retry interval |
| `credit balance is too low`, `insufficient_quota`, `out of credits`, spend cap, HTTP `402` | out of credits: retry interval |

A clock time without a date is the next time it comes round. It is read in the
agent's `agent_input.timezone` if set, else the time zone of the runner it
runs on, else `USAGE_LIMIT_DEFAULT_TZ`.

**Agent steps** (`claude-agent`, `langgraph-agent`): a parked run shows
`status: "waiting_quota"`, the step `waiting_quota`, and a `pause` (`step_id`,
`key`, `agent_id`, `message`, `resets_at`, `resume_at`, `since`, `waits`) in
`GET /api/v1/workflows/runs/{id}`. With `ignore_errors` a `fail_on_quota`
failure is ignored like any other; a parked step waits.

**Dynamic steps:** with `fail_on_quota: true` a job whose runtime is out of
quota fails the dynamic step. Otherwise the job goes back to `pending` with
`pending_reason: "usage_limit"` (the attempt records the limit in
`attempts[].usage_limit`, not counted against `max_retries`, the meta-agent not
asked) and the run is queued for the runtime; jobs on other runtimes go on.
When nothing but such jobs is left, the run is parked; when the queue resumes
it, the jobs whose runtime it may use start again with reason `resume`. A
meta-LLM call that finds its account out of quota fails or parks the run the
same way, and asks again when it is resumed. The tokens a pull request may use
are limited separately: [`limits.token_budget`](nodes.md#dynamic-token-budget).

The meta-LLM's quality check of a static agent step's output is not part of
this: it never blocks a step, and lets the output pass when its account is out
of quota (logged as a warning).

## Loops and the loop guard

A route may point back to an earlier step. Each time a step runs, carrier counts
it. When a step runs more than `max_loops` times (default 10) in one run, the
run fails. Set `max_loops` on the step that loops:

```yaml
- id: develop
  type: claude-agent
  agent_id: engineer
  max_loops: 3
  output_mapping: {passed: passed, feedback: feedback}
  routes:
    - {when: passed, next: done}
    - {next: develop, wait_seconds: 30}
```

These types are not counted: triggers, `ask_context`, `human_approval`,
`parallel`, `join`, `proceed_or`, `switch`, agent steps and `dynamic`. For an
agent loop, put `max_loops` on a counted step in the loop, or count iterations
yourself in a `python` step and route on the result.

A loop-back to an agent step gives the agent its previous task and result
(`previous_task`), so it can build on the last attempt.

## Pausing for people

Three things pause a run and wait for a person:

- `human_approval` — approve or reject. Run status `waiting_approval`.
- `ask_context` — answer questions. Run status `waiting_approval`, step status
  `waiting_clarification`.
- A destructive `data_source` call — approve the deletion. See
  [Deletion approvals](data-sources.md#deletion-approvals).

An agent can also stop and ask a question, and a `dynamic` step pauses at its
decision gates. Paused runs leave memory: state is checkpointed and the run
resumes from the same step after a restart. See
[Human in the loop](nodes.md#human-in-the-loop).

## Triggers

| Trigger | Step type | Starts a run when |
|---|---|---|
| Manual | — | `POST /api/v1/workflows/runs` or the UI |
| Schedule | [`cron`](nodes.md#cron) | the cron expression fires |
| Webhook | [`http`](nodes.md#http) | `POST /api/v1/webhooks/{workflow_id}` with a valid signature or token |
| Pub/Sub | [`pubsub`](nodes.md#pubsub) | a message arrives on the topic and matches the schema |
| Sentry | [`sentry_trigger`](nodes.md#sentry_trigger) | Sentry sends a matching issue webhook |
| Parent workflow | [`workflow`](nodes.md#workflow) | another workflow spawns this one |

A trigger step is a pass-through at run time: it copies what the trigger
delivered into state under its `output_key`. A run started by hand passes
through it with an empty payload, so a triggered workflow stays testable from
the UI.

## Script library

The list can be searched by words in names, descriptions and code. When a super admin chose a model for it
(section `library` of `/api/v1/settings`: `{"search_llm": {"provider": "…", "model": "…"}}`), people can also describe
what they need, and the model picks among the scripts they may use. The code of those scripts is sent to that model.

Reusable scripts live in MongoDB (`script_definitions`) and are referenced by
`script_id` from `python` steps and `python` parts of `combined_datasource`
steps. Each has a name, a description and the code. Saving from a Python node is
a save-by-name: an existing name answers `409` so the UI can ask before
overwriting.

**Inline bodies are captured on save.** A `python` step saved with inline `code`
and no `script_id` gets a library entry, and the step is rewritten to point at
it — whether the save came from the UI, the REST API, the chat assistant or the
management MCP server. Code an agent writes is therefore findable and editable
in one place instead of buried in one workflow's definition. The library id is
`<workflow_id>-<step_id>`, so re-saving updates that one entry and two workflows
with a `transform` step never fight over the same document. The inline `code`
stays on the step as the body the node shows when the library is unreachable;
`script_id` is what runs.

## Validation on save

Saving a workflow (REST, UI, chat assistant or management MCP) checks:

- `python` steps with `sandbox: false` need ADMIN when
  `AUTH_ENFORCE_PERMISSIONS` is on. Sandboxed steps, on any runtime, need WRITE.
  See [`python`](nodes.md#python).
- `combined_datasource` parts: references, sources, operations and scripts must
  exist; destructive operations are refused.
- `dynamic` steps: the agent pool, job slots and an authored plan must be
  consistent.
- `pubsub_publish` steps and agent `on_start_publish` hooks: structure.

The whole workflow is compiled as well: a step type that does not exist, a
removed type (`llm_structured`), a wrong condition or more than one route on a
step that allows only one is refused, with a message naming the step.
`carrier check` does the same for every stored workflow.

## Next

- [Node reference](nodes.md) — every step type, its fields and its output.
- [Agents and runners](agents.md) — the agents that agent steps run.
- [Data sources](data-sources.md) — the APIs that `data_source` steps call.
- [Events](events.md) — reusable Pub/Sub trigger configuration.
