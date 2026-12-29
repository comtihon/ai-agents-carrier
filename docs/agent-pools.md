# Runtime pools

A **runtime pool** is a set of [runner agents](acp-agents.md#runners-agents-on-users-machines)
— ACP agents on connected machines — that workflows run on. It lets a team
share machines without sharing each person's agents: a member joins by its
owner's choice, and the team's workflows then run on whichever member is free.

A pool has no prompt, tools or add-ons. Those stay on the **pool agent**: an
agent definition with `default_runtime: "pool"` and a `pool_id`. The pool only
decides which machine (and which ACP agent on it) runs the step.

!!! note "Not the dynamic step's `agent_pool`"
    A `dynamic` workflow step has an `agent_pool` field too: the list of agent
    definitions its meta-agent may place into jobs (`agent_id`,
    `max_instances`, `categories`, and per-entry `runtime` / `addons`). That is
    a different thing; see the [node reference](nodes.md). An `agent_pool`
    entry can run its agent on a runtime pool with
    `runtime: {kind: pool, pool_id: ...}`.

## Members

- A member is a runner agent: `default_runtime: "runner"`, `protocol: "acp"`.
  Other agents are refused.
- Only the agent's **owner** may add it, and only to a pool they can see — not
  even a super admin can add someone else's agent. Adding it is consent to run
  the pool's workflows on that machine, with whatever the machine can reach.
- Members can be private agents. The pool's users never get the member's
  definition; the API shows only its name, owner, machine and status.
- The owner may take the agent out at any time. Whoever may edit the pool, or
  an admin of its team, may remove any member, but never add one.

## How a step picks a member

Per workflow run:

1. A run without a member takes the next member in round-robin order that is
   online, not out of quota and not known to be
   [signed out](acp-agents.md#agent-logins). An online member that is out of
   quota is the fallback: the step then waits for its quota like any runner
   step. With only signed-out members online the step gets one of those, and
   fails with where to sign in.
2. Every later step of the run keeps that member while it is online, so all
   steps share one machine and its workspace. Jobs of a dynamic workflow and
   sub-workflow runs use the member of the run they belong to.
3. If the member goes offline and does not return within the grace period,
   the run moves to the next online member (recorded in the assignment's
   `previous`). A step that was running there starts again on the new member,
   in a fresh session, with the workspace the [s3 add-on](add-ons.md#s3) kept
   (if the agent has one), else an empty one.
4. If the member turns out to be out of quota or signed out while another one
   can work, the step and the run move on to that one in the same way.
5. When no member is online, the step waits — for `pool_wait_s`, or until one
   comes online. While waiting, every member is eligible again, the run's own
   member first.

The choice is stored (`acp_runtime_pool_assignments`) with compare-and-set,
so parallel steps of one run agree on a member, and a carrier restart
re-attaches to it. While a step waits for a member, the run state carries
`_pool_wait_<step>` (`pool_id`, `pool_name`, `since`, `wait_s`).

Concurrency limits apply twice: `max_concurrency` of the pool agent holds for all
its steps on whatever member, and a step on a member counts against that
machine's agent (`runner:<runner_id>:<acp_agent>`), see
[Concurrency limits](agents.md#concurrency-limits).

## Timing

| Setting | Agent override | Default | Meaning |
|---|---|---|---|
| `ACP_POOL_GRACE_S` | `agent_input.pool_grace_s` | `120` | How long a run's member may be offline before the run moves on. A pool step also waits only this long for its machine (instead of `ACP_RUNNER_WAIT_S`). |
| `ACP_POOL_WAIT_S` | `agent_input.pool_wait_s` | `0` | How long a step waits while no member is online, then fails. `0`: until one comes online. |

## API

Pools are owned resources: `visibility` is `private`, `team` or `public`, like
agents and workflows ([Access control](access-control.md#ownership-and-visibility)).

| REST (`/api/v1/runtime-pools`) | Management MCP | What |
|---|---|---|
| `GET /` | `list_runtime_pools` | pools the caller can see, with live member status |
| `POST / {id, name, description?, visibility?, team_id?}` | `create_runtime_pool` | create |
| `GET /{id}` | `get_runtime_pool` | one pool |
| `PUT /{id} {name?, description?, visibility?, team_id?}` | `update_runtime_pool` | edit |
| `DELETE /{id}` | `delete_runtime_pool` | delete; refused (409) while an agent uses it |
| `POST /{id}/members {agent_id}` | `join_runtime_pool` | the caller's own runner agent joins |
| `DELETE /{id}/members/{agent_id}` | `leave_runtime_pool` | remove a member |

A pool as returned lists its `members` (name, owner, machine, platform,
`acp_agent`, `online`, `usable`, `signed_in` (`yes`, `no`, `unknown`),
`auth_checked_at`, [`availability` and `quota`](acp-agents.md#availability-and-quota),
`last_seen`, `limited_until`, the runs holding it) and
sums: `member_count`, `online_count`, `available_count` (online, in quota and
not signed out), `platforms` (`{"linux": 2, "win32": 1}`), `agents`
(`{"claude": 3, "codex": 1}`) and `agents_online`.

## Example

```bash
# 1. A team admin creates a pool shared with the team
curl -X POST https://carrier.example.com/api/v1/runtime-pools \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"id": "team-machines", "name": "Team machines", "visibility": "team", "team_id": "<team id>"}'

# 2. Each person adds their own runner agent
curl -X POST https://carrier.example.com/api/v1/runtime-pools/team-machines/members \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"agent_id": "alice-laptop-claude"}'
```

```yaml
# 3. A pool agent: the role, run on the pool
id: fixer
name: Bug fixer
default_runtime: pool
pool_id: team-machines
protocol: acp
agent_input:
  system_prompt: "Reproduce the bug, fix it, and open a pull request."
  pool_grace_s: 300
addons:
  - {type: s3, bucket: my-workspaces, path: "runs/{workflow_id}"}
visibility: team
```
