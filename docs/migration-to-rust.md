# Moving to the Rust version

The backend is one Rust program, `carrier`, instead of a Python application.
The REST, WebSocket and MCP interfaces, the MongoDB documents, the image names,
the Helm values and almost all configuration variables are the same, so
carrier-bridge, runners and agents need no change. This page lists what is
different, and how to switch and go back.

In short:

1. Back up the database.
2. Run `carrier check` with the new image against it, and fix what it reports.
3. Read [What behaves differently](#what-behaves-differently) and adjust the
   configuration.
4. Stop the old version, then start the new one.

## Before the switch: `carrier check`

`carrier check` reads the configuration and every stored workflow, and prints
what would not start or would behave differently. It writes nothing, and can run
while the old version serves. Give it the environment of the running backend:

```bash
docker run --rm --env-file carrier.env ghcr.io/comtihon/ai-agents-carrier:<version> carrier check
```

```text
notice: workflow 'digest', step 'trigger': schedule '0 9 * * 1-5': day-of-week '1-5' fired on Tue,Wed,Thu,Fri,Sat, counted from Monday = 0. It now fires on Mon,Tue,Wed,Thu,Fri, counted from Sunday = 0 as in standard cron. To keep the old days write 'tue,wed,thu,fri,sat'
error: workflow 'triage', step 'route': step 'route': condition 'issue.level == "error"': attributes cannot be read; write ['level'] instead of .level (at character 7)
1 errors, 1 notices
```

An `error` is a workflow that cannot be started until it is changed; the exit
code is then 1. A `notice` is one that runs, but differently. Wrong or missing
configuration is reported the same way, all of it at once, and also stops the
server from starting.

Change workflows in the old version where both understand the result. Schedules
are the exception: numbers mean other days in each version, names (`mon-fri`)
mean the same in both.

### Scripts of the Python version

The Python version itself is no longer in the repository; its last state is the
tag [`v1.2.300`](https://github.com/comtihon/ai-agents-carrier/tree/v1.2.300).
Three scripts import it and are only there. Run them before the switch, in the
old backend's container, if you need them:

- `scripts/migrations/2026-12-10_datasource_secrets_to_references.py` replaces
  plaintext data source credentials with references (dry run by default;
  `--map <ds>=<CONFIG_NAME>`, `--map-ref <ds>=<secret>`, `--encrypt-unmapped`,
  `--verify`, `--apply`).
- `scripts/migrations/2026-12-17_cron_steps_to_schedules.py` creates the
  schedules of `cron` steps ahead of time. Not needed: carrier does it at startup.
- `scripts/cancel_duplicate_dependabot_runs.py` cancels duplicate runs that
  piled up before runs were limited to one per commit of a pull request.

## Switching

Do not let the two versions work on one database at the same time. They agree
on who executes a run, but not on the rest: each has its own schedules, its own
memory of processed events and its own record of which process serves.

**Helm.** Set the strategy for the switch, so that the old pod is gone before
the new one starts:

```yaml
strategy:
  type: Recreate
terminationGracePeriodSeconds: 90
```

Afterwards `strategy: {}` brings the rolling update back. With several replicas,
scale the old version to 0 first.

**Cloud Run.** The [instance takeover](deployment.md#one-serving-instance-instance-takeover)
of one version does not see the other, so nothing tells the old instance to go.
Delete the old revision, then wait until its instance count is zero before the
new one gets traffic. An instance lives on as long as a runner's websocket is
open: stop the runners (acp-web-proxy) for the switch, or wait for the request
timeout.

**What happens to runs.**

| State when the old version stops | In the new version |
|---|---|
| running | Continued from the last finished step, in every parallel branch, once the old lease has run out (`RUN_LEASE_TTL_S`; a minute for a run without a lease). The steps that were being worked on start again |
| waiting for an approval, an answer or an agent | Still waiting; continues with the decision or the agent's result. Parallel branches go on then, too, and each approval in them is asked for on its own |
| waiting for quota | Still in the queue |
| ended | Unchanged, readable |

LangGraph's checkpoints are not read: the position of a run is taken from its
document (`step_statuses` and `routing_log`). Loops count their rounds
(`max_loops`) anew.

**What starts from nothing.** These collections of the old version are not
read:

- `schedules`: every `cron` step starts with its next time. A time that fell
  into the switch is not caught up, `misfire: catch_up_once` included.
- the position in gbrain's event feed (also in `schedules`): `gbrain_events`
  triggers start with the next event, so **events that arrive between the stop
  of the old version and the first poll of the new one are not seen**. With
  `start_from: earliest` everything gbrain still keeps is delivered again.
- the markers of [default workflows](integration-packs.md): a default workflow
  that somebody deleted is **created again, once**. Delete it again, or switch
  it off.
- the records of processed GitHub and Sentry events: a webhook that is sent
  again across the switch can start a second run.

**What appears after the switch.**

- The housekeeping workflows `system-…`, switched on ([more](#periodic-work)).
- The default workflows of gbrain and Sentry, where these are configured, switched off.
- With a GitHub App from the environment (`GITHUB_APP_*`): `github-review-pull-requests`,
  `github-fix-pull-requests`, `github-update-forks` and `github-check-fork-update`,
  **switched off**. Your own workflows and routing rules stay as they are and go on
  deciding what happens to pull requests. With an App from the UI, or one you configure there
  later, nothing appears; the page suggests to
  [set them up](github-setup.md#set-up-default-workflows).
- Workflows that a setup created before stay unchanged. Only missing ones are added, also
  one you had deleted, once.

They appear where `WORKFLOW_BACKEND` stores workflows
([more](integration-packs.md#workflow-backends)).

## Rolling back

Point the image back at the last Python version, again with `Recreate`. The
Python version can still read everything it shares with the new one: runs,
workflows, agents, scripts, data sources, events, approvals, teams, runners,
pools and integration settings. The new collections (`carrier_key_values`,
`carrier_checkpoints`, `carrier_checkpoint_entries`,
`carrier_checkpoint_values`) are ignored; keep them if
you intend to come back.

- **Runs the Rust version started** have no LangGraph checkpoint. The Python
  version rebuilds the state from the finished steps and continues after the
  last of them *in the order of the definition*. For a run whose steps ran one
  after the other that is right, and one waiting for an approval asks again.
- **Runs in a loop or with parallel branches can pass an approval nobody gave**
  when the Python version continues them, or go on without the result of a
  branch: the last finished step may stand behind the one that waits. It does
  so when it starts. Before you roll back, let such runs end, or terminate or
  reject them. The list of unfinished runs is under `GET /api/v1/workflows/runs`.
- **Runs waiting for an agent** are kept only if the agent can still be
  reached, and may then not accept its result: let such runs end before you
  roll back, or start them again.
- **Schedules** continue from what the Python version last stored. A fire that
  became due in the meantime is run or skipped by the step's `misfire`; one the
  Rust version already ran is not repeated. Numeric weekdays mean the old days
  again.
- **Workflows that use something new** (`every` in a `cron` step, the
  `maintenance` step of the housekeeping workflows) do not work there. The
  housekeeping workflows, whose ids start with `system-`, fail to load with
  `Unknown step type 'maintenance'` in the log. That is harmless, the Python
  version does this work itself; other workflows are not affected.

## What behaves differently

### Schedules

- **Weekdays are counted as in standard cron**: 0 and 7 are Sunday, 1 is
  Monday. The Python version counted from Monday = 0, so `1-5` meant Tuesday to
  Saturday. Names mean the same in both.
- **Day of month and day of week, both restricted**, now match a day that fits
  *either*; it had to fit both.
- Expressions the old scheduler refused (`7`, for example) are accepted, so a
  schedule that never fired may start to.
- `every: 15s` (`5m`, `2h`) can be used instead of `schedule`.

`carrier check` prints a notice for each schedule concerned, with the
expression that keeps the old days.

### Conditions

Conditions in `routes`, `when` and `on_finish` are read when a workflow is
saved. What used to be found out while running, and then silently counted as a
missing key, is now an error:

- syntax errors, and functions or methods that are not supported;
- attribute access: write `issue['level']` instead of `issue.level`;
- f-strings, bytes, lambdas, imports.

An expression that is valid but names a key that is not in state still falls
back to a plain key lookup.

### Answers of `ask_context`

The output of an `ask_context` step holds the answers by the index of their
question, as the [documentation](nodes.md#ask_context) always said:
`{"0": "staging"}`. When somebody answered in the UI, the Python version stored
the whole decision instead: `{"approved": true, "corrections": {"0": "staging"},
"approver_name": …}`. A step that reads `answers.corrections` has to read
`answers` itself now, `{answers.0}` in a template and `answers['0']` in a
condition or script. Who answered is not stored.

`carrier check` prints a notice for each step concerned. It does not look into
scripts of the script library.

### Steps that went on after an error

A failed `llm`, `data_source`, `workflow`, `python` or `http_call` step fails the
run unless it has `ignore_errors: true`. The Python version, and the first 2.0
versions, stored the error and went on. [What to change](workflows.md#upgrade-step-errors).

### Scripts

- `python` steps with `sandbox: false` run in a child process with the
  backend's environment, no longer inside the backend. Of the packages the Python
  backend brought along, only `google-cloud-storage`, `google-auth` and `requests`
  are there (since 2.0.1). Others (`httpx`, `pymongo`, …) are gone, and `app.…`
  cannot be imported. Build the image with `--build-arg SCRIPT_PACKAGES="…"` for
  the ones you need; it replaces the default list.
- Sandboxed scripts are unchanged. The sandbox still needs Linux on x86_64.

### `on_finish`

The steps of `on_finish` run at most once. That they started is stored before the
first one runs, so after a crash in between they are not repeated. Do not rely on
them for work that has to happen.

### Templates

`{env.NAME}` reads the variables in `TEMPLATE_ENV_ALLOWLIST`, as before. Besides
names that look like a secret, a variable whose value contains a secret carrier
knows is refused; the log names both at startup.

### Periodic work

Housekeeping (lost agents, the quota queue, volumes, warm pods, definition
repositories, releases of acp-web-proxy, GitHub checks, approval deadlines, data
stream retention, new gbrain events) is done by workflows that carrier creates at its first start.
They are listed with the others under the ids `system-…` and can be edited;
switching one off stops that work. The variables for their intervals
(`QUOTA_QUEUE_TICK_SECONDS`, `PROXY_RELEASE_CHECK_INTERVAL_S`, …) are used when
such a workflow is created or reset, not afterwards.

### Network and credentials

- **Addresses entered in the UI** for GitHub, gbrain and Sentry are requested
  through the client that refuses internal hosts. For a server in your own
  network, list its host in `EGRESS_ALLOWED_INTERNAL_HOSTS`. Addresses from the
  deployment's configuration are not restricted.
- **A stored secret belongs to its host.** When the address of an integration,
  a data source or a definition repository moves to another host, its secret has
  to be entered again; so do the deployment's secrets when its configuration is
  first overridden in the UI.
- **Definition repositories need git 2.37** or newer for `https`, 2.31 for
  `ssh`. Older versions ignore options that hold a connection to the checked
  address, and carrier refuses to sync with them. The image has a newer one.

### Error reporting

With `SENTRY_DSN`, logged errors and panics are sent to Sentry as before. A
report has the fields of the log line instead of a Python stack trace, and no
breadcrumbs. `SENTRY_TRACES_SAMPLE_RATE` reports the duration of whole requests,
without spans inside them.

### No longer available

- `/docs`, `/redoc` and `/openapi.json`. The [API reference](api.md) lists the
  routes.
- LangSmith tracing. `LANGCHAIN_*` no longer sends anything; the stored link of
  an old run is still shown.
- MCP servers with `transport: sse`. They are reported as unavailable; use
  `streamable_http`.

## Configuration variables

New:

| Variable | Meaning |
|---|---|
| `PORT` | The port the server listens on, default `8000`. The chart passes `config.PORT` on to the container port and the probes |
| `RUST_LOG` | What is logged: `info` (default), `debug`, `carrier_workflow=debug,info` |

Without effect; the log names each one that is set. Remove them when convenient:

| Variable | Instead |
|---|---|
| `LANGCHAIN_*` | — |
| `STATE_DIVERGENCE_PROBE` | — |
| `RUN_OWNERSHIP_ENABLED` | runs always have an owner |
| `RUN_ACQUIRE_WAIT_S` | a run is resumed by the replica that owns it |
| `STREAM_GCS_PROJECT` | the bucket name is enough |
| `ENVIRONMENT` | `SENTRY_ENVIRONMENT` for error reports |
| `DEBUG` | `RUST_LOG` |
| `APP_NAME` | — |
| `LLM_MODEL` | `default_model` in `LLM_INTEGRATIONS`, or the step's model |
| `GOOGLE_APPLICATION_CREDENTIALS_JSON` | a file named by `GOOGLE_APPLICATION_CREDENTIALS`, or the platform's identity |

## Image and chart

- The image starts `carrier serve`. `carrier check` and `carrier healthcheck` are
  the other commands; the image's health check uses the latter. A `command` or
  `args` with `uvicorn` in your own manifests has to go.
- User (10001), port, volumes, `helm`, `git`, `uvx` and `python3` are as before,
  and so are the contents of the `full` image.
- New values: `strategy` and `terminationGracePeriodSeconds`. On SIGTERM the
  backend finishes open requests, stops its runs and gives them up, which takes
  up to about 70 seconds; a pod killed earlier leaves them to be found when their
  leases run out.
- The chart's Role now includes `pods/attach`, which a script on the `k8s`
  runtime needs to receive a data stream.
