# gbrain workflow pack

carrier's default workflows for a gbrain brain running with
`jobs.executor = external`: they replace gbrain's autopilot, minion workers
and dream cycle. They are created **disabled** the first time a brain (global
or a team's) is connected; an integration admin turns on the ones they want.
Edit them freely; **Recreate default workflows** resets them to these files
(keeping on/off), and a **duplicate** is never touched by it. See
`docs/integration-packs.md` for the mechanism and `docs/gbrain.md` for the
executor setup.

Workflows **per brain** run what gbrain limits to the brain's own source.
Workflows **per server** (`per_server: true`) exist once for all brains on one
gbrain server; their steps say `brain: server` and run only for brains the
server-wide job is enabled for (`docs/gbrain.md`, *Server-wide jobs*).

| default_key | trigger | what it runs | kind |
|---|---|---|---|
| `sync-on-change` | `gbrain_events` `source_changed`, `github_webhook` | sync → extract → extract_facts → embed of that source | static |
| `extract-facts` | cron every 2 h (:45) + `facts_pending` event | extract_facts → consolidate | static |
| `lint-integrity` | cron 03:30 UTC | orphans | static |
| `daily-maintenance` | cron 04:30 UTC | the other inline phases of one source, in gbrain's order (extract … calibration_profile); a failing phase is recorded and the pass goes on | static |
| `dream-patterns` | cron 02:30 UTC | plan → per item: agent → submit | agentic loop |
| `dream-enrich-thin` | cron 05:30 UTC | plan → per item: agent → submit | agentic loop |
| **per server** | | | |
| `ingest-on-receive` | `gbrain_events` `ingest_received` + cron hourly | ingest (POST /ingest captures) → embed | static |
| `embed-backfill` | cron every 30 min + `embed_backlog` event | embed | static |
| `facts-drain` | cron every 2 h (:15) + `facts_pending` event | facts_drain (gbrain's facts-absorb jobs) | static |
| `server-lint` | cron 03:00 UTC | lint → backlinks | static |
| `server-maintenance` | cron 04:00 UTC | the other inline phases of the whole server, in gbrain's order (sync … embed, learning_derive, purge, bookkeeping_gc); a failing phase is recorded and the pass goes on | static |
| `dream-synthesize` | cron 01:30 UTC | plan → per item: agent → submit | agentic loop |
| `dream-drift` | cron Mon 05:00 UTC | plan → per item: agent → submit | agentic loop |

`sync-on-change` is per brain although sync and embed are server-wide: its
event is about the brain's own source, and extraction needs the synced pages.
Both steps are skipped while their jobs are not enabled for the brain.

`facts-drain`, `server-lint` and `server-maintenance` took over the
server-wide phases of `extract-facts`, `lint-integrity` and
`daily-maintenance`, at the schedules those had: an older version of them that
is still on and the new ones never do the work twice. *Recreate* moves to the
new layout and switches the new ones on where the old ones were.

`agents/gbrain-maintainer.yaml` is the agent the dream workflows use. It is
created once if absent and never overwritten: set its runtime and model to
what this carrier runs agents on. Like the workflows, only
the integration's administrators see it.

## Why static, and why the dream phases are a loop rather than `dynamic`

**Inline phases are static workflows.** gbrain does the work itself
(`run_maintenance`), in bounded batches under its cycle lock; carrier only
decides *when* and *in which order*. There is no decision for an agent to
make, so a fixed chain of `gbrain_maintenance` steps is the cheapest and most
predictable form: no LLM, deterministic order, each phase resumable from its
cursor.

**Agentic phases are a static loop with one agent step per item**, not a
`dynamic` step:

- gbrain already plans the work (`plan_maintenance` returns the items, each
  with its instructions, context, `slug_prefixes` and `max_usd`). A dynamic
  step's meta-agent would re-plan what is already planned, adding an LLM
  dispatcher call per event and non-determinism for no gain.
- Items are independent and homogeneous: the same agent, the same shape of
  answer. Nothing needs rewinding, validation jobs or human questions.
- Least privilege per item: each visit of the agent step gets a brain grant
  whose write prefixes are *that item's* `slug_prefixes` (the step's
  `brain_write_prefixes: "{item.slug_prefixes}"`, still bounded by
  `GBRAIN_WRITE_PREFIXES_ALLOWED`). A dynamic job pool grants per job from
  the workflow's prefixes and cannot narrow per item.
- The result goes back through `submit_maintenance_result`, so gbrain
  validates it and applies its own derived-write trust caps.

## Cost caps

Defaults are conservative and are plain step fields, editable in each workflow:

- `gbrain_maintenance`: `max_usd_per_batch` (passed to each `run_maintenance`
  call) and `max_usd` (no batch starts once the step spent it). Phases that
  spend no LLM tokens (sync, extract, lint, …) have none.
- dream workflows: `plan_maintenance` asks for at most `max_items: 10`, and
  `gbrain_next_item`'s `max_usd: 2.0` stops taking items once the sum of
  their `max_usd` would exceed it. gbrain meters spend per client as well.

## Scheduling

Cron steps run on carrier's distributed schedules (one replica per fire).
Every cron workflow has `max_pending: 1`: a fire is skipped while the
previous run is still going, so a slow pass never stacks up. `misfire`:

- `catch_up_once` for the nightly passes and lint/integrity: a missed night
  (carrier was down) runs once when carrier is back.
- `skip` for the dream phases, embedding backfill and facts: a late dream
  run would land in working hours and spend budget twice in one day; the
  frequent ones simply run at their next time.

`gbrain_events` (sync-on-change) is an interval schedule of its own
(`poll_interval_s`), brought forward by gbrain's wake push.

Together the pack runs **every phase of gbrain's cycle** (`ALL_PHASES`) plus
the `ingest` drain, and listens to every outbox event type; a test
(`crates/integrations/src/gbrain/pack_tests.rs`) fails when one has no workflow.

## Phase names

The `phase` values are gbrain's (`list_maintenance_phases`). A brain that
does not offer a phase answers the step with an error; remove that step or
set `ignore_errors: true` on it.
