# Statistics

Carrier counts what is used: runs, tokens of agents and of its own LLM calls,
bytes read from and written to data sources, events, scripts. The counters are
stored apart from the runs, so deleting runs does not change any statistics.

## What is counted

| What | When | Notes |
|---|---|---|
| Run | when it ends | one retried later stays one run, with its last outcome; one with [ignored failures](workflows.md#run-status-and-outcome) ("completed with errors") succeeded, one somebody terminated failed. Runs with ignored failures that ended before this rule stay counted as failures |
| Agent step | at the end of every attempt | tokens as the agent reports them, also of a failed attempt; an agent that reports none counts with zero tokens |
| LLM calls of carrier | with their run | without what the provider's prompt cache answered |
| AI search of the script library | at once | for the person who asks and their team; not part of the statistics of runs |
| Answer in the [chat](chat.md) | at once | for the person who asks and their team, also when an agent answers; not part of the statistics of runs, agents and runtimes |
| Data source call | when it is over | bytes in: bodies of the answers; bytes out: bodies of requests of operations that write. An answer from carrier's cache costs nothing |
| Event | when its message is settled | Pub/Sub only; once per message, however many workflows it starts |
| Script | when it starts | scripts of the library, not code written into a step |

Work through a runtime pool belongs to the pool, divided by its members. It is
not counted for the machine a second time.

## How long

Counters per hour are kept for 35 days, counters per day for 13 months. The
system workflow **Usage statistics retention** (`usage.sweep`) deletes older
ones. When an agent, script or workflow was last used is kept for good.

Nothing is known of the time before carrier began to count. Every answer says
when that was (`recorded_since`). The first pass of the system workflow counts
the runs of the last 30 days that are still stored (at most 20,000), with their
outcome and without their tokens; `runs_since` says how far back that goes.

## Who sees what

Statistics follow the visibility of the definitions ([access control](access-control.md)):

- Usage counts for a caller who may see its workflow. An agent, runtime, data
  source or script they may not see is not named; what a visible workflow used
  through it is only in the totals.
- Usage of deleted definitions is shown to super admins. The totals of a team
  include it, without a name.
- Carrier's own workflows and shipped agents are shown to super admins only, who
  can leave them out (`include_system=false`).
- Numbers per person are shown to the admins of the person's team and to super
  admins, and only for workflows they may see.
- How often an event arrives is visible to everybody who may read events.

The routes are in the [API reference](api.md).
