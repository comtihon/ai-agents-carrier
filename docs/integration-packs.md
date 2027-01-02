# Integration workflow packs

An integration (gbrain, Sentry and GitHub) can ship
**default workflows**: ready-made workflows created for an admin the first
time the integration is connected, so nobody builds them from scratch.

## Files

`<INTEGRATION_PACKS_PATH>/<integration>/*.yaml` — the image ships them in
`/opt/carrier/integration-packs` (the repository's `graphs/integrations/`),
outside `GRAPH_DEFINITIONS_PATH`, which a ConfigMap may replace. One file per
workflow: an ordinary workflow definition (`name`, `description`, `steps`,
`brain_access`, …, no `id`) plus

- `default_key`: stable name of the default workflow (`sync-on-change`);
- `pack_version`: bumped when the file changes;
- `per_server: true`: there is one for all scopes that share a server (gbrain:
  brains with the same URL), not one per scope;
- `split_from`: the default workflow that did this work before. When *recreate*
  replaces an older version of that one while it is on, this one is switched
  on, so that nothing stops running;
- `keeps_earlier: true`: applying a setup does not replace an installed earlier
  version (see [Upgrades](#setups)), because this one starts other agents.

`agents/*.yaml` holds agent definitions the pack's workflows use; each is
created once if absent and never overwritten.

## Packs

| Integration | Pack | Default workflows | Agents |
|---|---|---|---|
| gbrain | `graphs/integrations/gbrain/` | maintenance phases and dream cycle (see its README) | `gbrain-maintainer` (created once if absent) |
| Sentry | `graphs/integrations/sentry/` | `fix-pr`: new or reopened error → fix PR, link on the issue | none: the built-in `carrier-default` |
| GitHub | `crates/integrations/packs/github/` (in the binary) | `review-pull-requests`, `fix-pull-requests`, `update-forks`, `check-fork-update`; by a [setup](#setups), or [switched off](#switched-off) | the [built-in](agents.md#the-built-in-agents) `carrier-coder`, `carrier-validator`, `carrier-bug-spotter`; `github-reviewer` and `github-coder` only for what earlier versions installed |

Sentry's steps (`sentry_trigger`, `sentry`) stay built in: anyone can use them
in their own workflows; only the pack's workflows carry `integration: sentry`.

## Workflow fields

| Field | Meaning |
|---|---|
| `integration` | `"gbrain"`, `"sentry"` or `null`. Set on a default workflow, on any workflow saved with that integration's step types, and kept by copies. Such a workflow is listed, readable and editable only by users who may modify the integration (super admins) — for everyone else it does not exist (404), whatever its visibility or grants. |
| `managed_by` | `"integration:gbrain"` / `"integration:sentry"` on a default workflow, `"chat"` on the one that has the [work](chat.md#work) a user starts in the chat, else `null`. Only default workflows are touched by *recreate*. |
| `default_key` | The pack entry it came from. |
| `pack_version` | The pack version it was created or last recreated from. |

The server sets all four; a client cannot set or clear them. Editing a
default workflow keeps them.

## Who sees it

Workflows and agents an integration ships are for its administrators only: whoever may
configure the integration (super admins) sees and changes them, and for everyone else they do
not exist, whoever is recorded as their owner. This holds for every integration.

The owner is the admin who applied the [setup](#setups). What carrier creates by itself at
start has no owner; saving it makes the admin who does its owner. They are stored as
`private` (workflows of a team's own integration as `team`), which matters for what they may
[use](access-control.md#ownership-and-visibility): with an owner in a team they can run on a
[runtime pool](agent-pools.md) shared with that team.

A private agent works only in its owner's workflows. So that a pack also works for a team,
and for a second admin who applies another setup later, carrier grants a shipped agent to
exactly the workflows of the pack that name it.

**Upgrading.** Earlier versions made the agents visible to everybody and stored all of it as
`public`. The first start with this version changes that, also for what is installed already;
owner, runtime, model, prompt and switch stay as they are. When other workflows use a shipped
agent, it stays `public` so that they go on working and can be saved. Only admins see it all
the same, and the log names those workflows (`other workflows use a shipped agent`).

## Lifecycle

- **Seed.** The first time an integration is active for a *scope* — the global
  configuration, or a team with its own (e.g. a team gbrain brain) — every pack
  workflow is created **disabled**, with id `<integration>-<default_key>`
  (global, [private](#who-sees-it)) or `<integration>-<default_key>--<team id>` (shared with
  that team). Sentry is configured for the whole carrier, so it has only the
  global scope. A marker in Mongo makes this happen once per scope and
  [place the workflows are stored in](#workflow-backends), on whichever replica
  gets there first: when the settings are saved in the UI, and at startup for
  deployment-configured scopes. Deleting a default workflow does not bring it
  back on restart. If creating one fails, carrier tries again at the next start.
  GitHub's are created by themselves [in one case only](#switched-off).
  A `per_server` workflow is created in one scope of each server only: where
  the workflow it was split from is on, else in the first one. Copies that
  earlier versions created in every scope are neither changed nor deleted.
- **List.** `GET /api/v1/integrations/{integration}/default-workflows[?team_id=]`
  → `[{default_key, workflow_id, state, enabled, name, description,
  pack_version, installed_version, awaits_setup, scope}]`, `state` being `default`
  (unchanged), `modified` (edited, or from an older pack version) or
  `missing` (deleted). Turning a workflow on or off is not a modification.
  A `per_server` workflow also has `per_server: true`; its `scope` says where
  it is, which may be another team than was asked for, and `duplicates` lists
  the ids of left-over copies in other scopes (the one that is on counts as
  the workflow). They can be deleted.
- **Recreate.** `POST /api/v1/integrations/{integration}/default-workflows/recreate`
  with `{team_id?}` resets every default workflow of the scope to the pack and
  creates missing ones → `{recreated: [ids], created: [ids]}`. Each keeps its
  on/off state. A workflow that has the id but is not managed by the pack is
  left alone. A `per_server` workflow is reset only from the scope it is in;
  `switched_on: [ids]` names those switched on because of `split_from`.
- **Duplicate.** `POST /api/v1/workflows/{id}/duplicate` with `{name?}` copies
  any workflow the caller can see: new id (`<id>-copy-<hex>`), `enabled:
  false`, same steps and scope, owned by the caller. It keeps `integration` but
  drops `managed_by` / `default_key` / `pack_version`, so a recreate never
  overwrites it: copy a default workflow before customising it if you want to
  keep your changes.

Errors: 403 for a caller who may not modify the integration, 404 for an
unknown integration (or one without a pack), 409 when the integration is not
configured for the scope.

## Setups

A setup is a selection an admin makes: some workflows of the pack, the agents they
need, the rules that start them, and the prerequisites. The files are part of the
binary, and nothing works before somebody selects it.

`setups.yaml` of the pack describes them: `key`, `name`, `description`, `includes`
(other setups it brings along), `workflows`, `at_least` (versions of them, or of included ones, it cannot do
without), `agents` (the built-in or shipped ones its workflows
name for [roles](agents.md#roles) nobody else has), `needs`,
`rules`, each with an `origin` that never changes, and `options`. carrier's core knows nothing about what is in there. What
only the integration can do is behind one interface, `SetupSupport`
(`crates/workflow/src/packs/setups/`): list targets, check prerequisites, install rules,
propose changes. Another integration gets the API, the MCP tools and the wizard by
shipping a `setups.yaml` and implementing it.

An **option** has a `key`, `name`, `description` and `type`: `text`, `schedule`, `time_zone`,
`choice` (with `choices`), `targets` (a list) or `target_settings` (by target, an object with
`fields`). With `sets: {workflow, step, field}` it is that field of the shipped workflow: the
default is what the pack has, the value what the installed workflow has, and applying the
setup writes it there. Without `sets` it is only an answer for the prerequisites. The
default of a `choice` is then its first one, and carrier remembers the answer a setup was
applied with last, for the whole integration; an empty text takes it back. The API
returns `options: [{key, name, description, type, choices, fields, default, value}]`; `value`
is `null` when there is nothing to show, or when somebody removed the step. Send only the options that
shall change. A workflow with a changed option counts as `modified`, and *recreate* resets it
to the defaults.

A setup without `rules`, such as one with a scheduled workflow, needs no targets. The API says
so with `needs_targets`, which counts the setups it includes as well.

- **Nothing of yours changes.** Agents, workflows and rules that are there are kept,
  edited or not. When an id belongs to something people made, the setup is refused
  before anything is written. Applying it again adds only what is missing, and changes
  the options you give another value (`outcome: updated`).
- **Upgrades.** A new version of a shipped workflow does not replace the installed one by
  itself; *recreate* does, for installed ones. Applying a setup replaces one that is still as
  an earlier version was shipped (`outcome: updated`) and keeps its options, its owner and
  whether it is on. A version marked `keeps_earlier` does this only where the setup cannot work
  with the installed one (`at_least`); else the earlier one stays until somebody uses *recreate*.
  One that somebody edited stays. If it is older than the setup needs
  (`at_least`), that is a required need `workflow`, and nothing is installed until
  somebody resets it. carrier recognises an earlier version by its copy in
  `packs/<integration>/earlier/`: whoever raises a `pack_version` puts the old file there,
  one for each text that was shipped under that number.
- **Owner.** What a setup creates is private and belongs to the admin who applied it
  ([who sees it](#who-sees-it)).
- **Changes outside carrier**, such as files of a repository, are proposed for a person
  to accept, and only when `propose_changes` is set.

### Moving from `github-coder` and `github-reviewer` {#move-to-built-in}

From version 3 of `review-pull-requests`, version 8 of `fix-pull-requests` and version 2 of
`check-fork-update` on, the shipped workflows use the [built-in agents](agents.md#the-built-in-agents). An update of
carrier changes nothing by itself: installed workflows keep their version and their agents,
and `github-coder` and `github-reviewer` are neither changed nor deleted. The built-in agents
appear in the list of agents, and no installed workflow starts them.

To move:

1. Give the built-in agents the runtime, model and limits of the old ones, and copy rules you
   added to the old prompts to `agent_input.additional_instructions`. Without a runtime they run on
   that of the workflow's owner.
2. *Recreate* the workflows of the integration. That resets **all** installed workflows of its
   pack, also options such as the time of the nightly update; note yours before.
3. The review then has **two** agents, the validator and the bug spotter, which costs more tokens.
   carrier approves only when both pass the pull request.
4. Once no workflow uses them any more, you can delete `github-coder` and `github-reviewer`.

A workflow of your own, or a copy of a shipped one, goes on with the agents it names. Agents of
yours with a fitting [role](agents.md#roles) come first, as before. For a bug spotter of your
own, give an agent the role `bug-spotter`; if that is missing in your list of roles, a super admin
adds it in the settings.

### Version 4 of `review-pull-requests` {#review-4}

carrier reads the pull request once and gives it to the bug spotter in its prompt; after a push only
what is new ([how](github-setup.md#bug-spotter-reads)). The agents and what becomes of their verdicts are
as in version 3. An installed version 3 keeps working as it is. To change to version 4, *recreate* the
workflows of the integration, as [above](#move-to-built-in). If yours names an additional App in `app`, set
it again, now in the step `change`, too: else carrier does not find its last review, and the bug spotter
always gets the whole change. The first review after that looks at the whole change, because earlier ones do
not say whether somebody looked for bugs.

### Without the wizard: created, but switched off {#switched-off}

Who configures the GitHub App in the UI is asked by the wizard. Who configures it
through the environment (`GITHUB_APP_*`) is not. So carrier then creates the
workflows of GitHub's pack at start, **switched off**, once per place like all default
workflows: one you delete does not come back by itself. It creates no routing rules, and
changes nothing in repositories. The [built-in agents](agents.md#the-built-in-agents) are created with
any git integration, and do nothing by themselves.

| The main App comes from | At start |
|---|---|
| the environment | missing workflows are created, switched off |
| the UI | nothing; the wizard asks |
| both: the UI overrides the environment | nothing, as for the UI. If you remove the App in the UI, that of the environment counts again, and the workflows are created at the next start at the latest |

- **Setting them up.** They count as *not set up*: the API marks them with
  `awaits_setup: true`, and the wizard is still suggested. A setup switches such a
  workflow on, sets your options, makes you its owner, and adds the rules
  (`outcome: updated`).
- **What you touched is yours.** The first time somebody saves the workflow, the mark is
  gone for good, also if it is switched on and off again. A setup then leaves it as it is, and
  one that is off stays off (`outcome: switched_off`).
- **Switching one on by hand** works, too. It then runs only where a rule or a schedule
  starts it. It has no owner, and a later setup does not change that. It works
  with the built-in agents, or with agents with the right [role](agents.md#roles) that have no
  owner either.
- **Who sees them.** Only those who may modify the integration, as for all its workflows.

The routes are in the [API reference](api.md); [GitHub's setups](github-setup.md#set-up-default-workflows)
show how they are used.

## Workflow backends

Default workflows appear where `WORKFLOW_BACKEND` stores workflows:

- `mongodb`: as documents in MongoDB. Recommended.
- `localfiles`: as YAML files in `GRAPH_DEFINITIONS_PATH` (in the image
  `/app/graphs`). Carrier (user 10001 in the image) must be able to write there,
  and the directory must outlive the container.

The seed markers are always in MongoDB, but each place has its own. A new or
emptied directory gets the default workflows, and so does MongoDB when you
switch to it. For this, carrier keeps an id in the hidden file `.carrier-id` of
the directory. Leave it there: without it, the directory counts as new.

If carrier cannot write to the directory (a ConfigMap mount), the log says so at
each start and no default workflows are created. The workflows in the directory
still work. Make it writable or set `WORKFLOW_BACKEND=mongodb`, then restart.

A directory from a carrier without `.carrier-id` keeps its state: default
workflows that were deleted stay deleted. If such a carrier created its default
workflows as files and you now switch to `mongodb`, they are not created again:
use *recreate*.
