# Integration workflow packs

An integration (gbrain and Sentry today; GitHub can follow) can ship
**default workflows**: ready-made workflows created for an admin the first
time the integration is connected, so nobody builds them from scratch.

## Files

`<INTEGRATION_PACKS_PATH>/<integration>/*.yaml` — the image ships them in
`/opt/carrier/integration-packs` (the repository's `graphs/integrations/`),
outside `GRAPH_DEFINITIONS_PATH`, which a ConfigMap may replace. One file per
workflow: an ordinary workflow definition (`name`, `description`, `steps`,
`brain_access`, …, no `id`) plus

- `default_key`: stable name of the default workflow (`sync-on-change`);
- `pack_version`: bumped when the file changes.

`agents/*.yaml` holds agent definitions the pack's workflows use; each is
created once if absent and never overwritten.

## Packs

| Integration | Pack | Default workflows | Agents |
|---|---|---|---|
| gbrain | `graphs/integrations/gbrain/` | maintenance phases and dream cycle (see its README) | `gbrain-maintainer` (created once if absent) |
| Sentry | `graphs/integrations/sentry/` | `fix-pr`: new or reopened error → fix PR, link on the issue | none: the built-in `carrier-default` |

Sentry's steps (`sentry_trigger`, `sentry`) stay built in: anyone can use them
in their own workflows; only the pack's workflows carry `integration: sentry`.

## Workflow fields

| Field | Meaning |
|---|---|
| `integration` | `"gbrain"`, `"sentry"` or `null`. Set on a default workflow, on any workflow saved with that integration's step types, and kept by copies. Such a workflow is listed, readable and editable only by users who may modify the integration (super admins) — for everyone else it does not exist (404), whatever its visibility or grants. |
| `managed_by` | `"integration:gbrain"` / `"integration:sentry"` on a default workflow, else `null`. Only these are touched by *recreate*. |
| `default_key` | The pack entry it came from. |
| `pack_version` | The pack version it was created or last recreated from. |

The server sets all four; a client cannot set or clear them. Editing a
default workflow keeps them.

## Lifecycle

- **Seed.** The first time an integration is active for a *scope* — the global
  configuration, or a team with its own (e.g. a team gbrain brain) — every pack
  workflow is created **disabled**, with id `<integration>-<default_key>`
  (global, public) or `<integration>-<default_key>--<team id>` (shared with
  that team). Sentry is configured for the whole carrier, so it has only the
  global scope. A marker in Mongo (`integration_pack_markers`) makes this happen
  once per scope, on whichever replica gets there first: when the settings are
  saved in the UI, and at startup for deployment-configured scopes. Deleting a
  default workflow does not bring it back on restart.
- **List.** `GET /api/v1/integrations/{integration}/default-workflows[?team_id=]`
  → `[{default_key, workflow_id, state, enabled, name, description,
  pack_version, installed_version, scope}]`, `state` being `default`
  (unchanged), `modified` (edited, or from an older pack version) or
  `missing` (deleted). Turning a workflow on or off is not a modification.
- **Recreate.** `POST /api/v1/integrations/{integration}/default-workflows/recreate`
  with `{team_id?}` resets every default workflow of the scope to the pack and
  creates missing ones → `{recreated: [ids], created: [ids]}`. Each keeps its
  on/off state. A workflow that has the id but is not managed by the pack is
  left alone.
- **Duplicate.** `POST /api/v1/workflows/{id}/duplicate` with `{name?}` copies
  any workflow the caller can see: new id (`<id>-copy-<hex>`), `enabled:
  false`, same steps and scope, owned by the caller. It keeps `integration` but
  drops `managed_by` / `default_key` / `pack_version`, so a recreate never
  overwrites it: copy a default workflow before customising it if you want to
  keep your changes.

Errors: 403 for a caller who may not modify the integration, 404 for an
unknown integration (or one without a pack), 409 when the integration is not
configured for the scope.

## Workflow backends

Both backends work. With `WORKFLOW_BACKEND=mongodb` the workflows are
documents like any other. With `localfiles` they are written as YAML files to
`GRAPH_DEFINITIONS_PATH`; if that directory is read-only (a ConfigMap mount)
seeding fails with an error in the log, the marker stays (no retry on every
restart), and the admin can mount a writable directory and use *recreate*.
The seed markers always need MongoDB.
