# Access control

Who may call what: roles, ownership, teams and the login script.

## Role-based permissions

Authentication answers *who is calling*; this answers *what they may do*. Five
coarse tiers, and the mapping from identity-provider role names onto them is
entirely configuration, so no deployment's role names live in this repository:

| tier | grants |
|---|---|
| ACCESS | may reach the API at all — the tenancy gate |
| READ | read workflows, runs, definitions, data sources, traces |
| WRITE | create, edit and run workflows; control runs |
| DELETE | delete workflows, runs, agents, data sources |
| ADMIN | `python` steps with `sandbox: false`, which execute with the backend's environment and rights (see [`python`](nodes.md#python)). Sandboxed steps, `local` included, need only WRITE |

ADMIN is not "WRITE plus a bit": its blast radius is the backend and
every credential it holds, not the data.

**How a requirement is derived.** REST routes take theirs from the HTTP method
(`GET`→READ, `POST`/`PUT`/`PATCH`→WRITE, `DELETE`→DELETE, anything unknown→WRITE),
so a newly added route inherits a sane requirement instead of defaulting to
unprotected. The tool surfaces — `/mcp/management` and the chat agent, which both
arrive as one `POST` — cannot use the method, so every tool has a permission of
its own in `crates/server/src/plugins/management/tools.json`. A test compares it
with what the tool checks, so a new tool fails the suite until it is classified.

**Principals that are not users.** The `/mcp/management` static API key is a
shared secret with no person behind it: it gets READ/WRITE/DELETE and never
ADMIN. Callers that authenticate by another mechanism and carry no roles at all —
Slack HMAC callbacks, signed webhooks, Pub/Sub triggers, agent-container
callbacks — bypass this model entirely (see
`crates/auth/src/public_paths.rs`); nothing about enforcement changes them.

**A login token is the person.** Carrier validates tokens of your identity provider and does not
issue them, so it cannot tell a request of the UI from one of a script or an agent that holds the
same token. Carrier never hands such a token to an agent. Do not do it either: on the REST API the
agent could then also approve what has [`login_required`](nodes.md#human_approval).

**Shadow mode.** With `AUTH_ENFORCE_PERMISSIONS=false` the model is still
evaluated on every authenticated request and every would-be denial is logged
while the request is served, so turning enforcement on is an evidence-based
decision. Read the evidence before flipping it:

```bash
# Every caller that would be locked out, over the last week
gcloud logging read \
  'resource.type="k8s_container"
   AND resource.labels.namespace_name="langgraph"
   AND textPayload:"RBAC shadow"' \
  --project <gcp-project> --freshness=7d --format='value(textPayload)' | sort | uniq -c | sort -rn
```

Each line names the subject id, the permission it would have been denied, the
roles it actually holds, and the method and path. An empty result over a full
business cycle is the go signal; a subject with `roles=[]` is the expected
failure and means its token carries no roles claim — the identity provider needs
to assert roles for that client (and the client to request the roles scope)
*before* enforcement goes on, not after.

Recommended order: deploy with enforcement off → read the query above → fix any
roleless client → enforce in a non-production environment → enforce in
production.

### Chat sessions

Who has READ and WRITE can use the [chat](chat.md), once `CHAT_ENABLED` is set. Every tool of the assistant checks the
permission it needs, with what the writer of the message may do when it is answered; their roles are those of their
last request. The static API key has no session: one belongs to a person. All this gives nobody a session with
an agent on a machine.

A [session on a machine](api.md#chat-sessions) lets a person run commands on the machine of an agent. That takes
`CHAT_SESSIONS_ENABLED=true` and the permission CHAT_SESSIONS, also to read one, which only the roles in
`AUTH_CHAT_SESSION_ROLES` have: no other role includes it, ADMIN and SUPER_ADMIN neither, and shadow mode
does not give it away. READ, WRITE and DELETE are needed besides it, because an agent can do all of
that; in shadow mode every authenticated caller has those three.
The static API key never has it. Without authentication (`OAUTH_ENABLED=false`) everybody does, once the
setting is on.

A session belongs to the user who began it, and is private unless it says otherwise. For anybody else, super admins
included, a private one does not exist (404). The owner can share it with their team or make it public, with the meaning
these words have for [everything else](#ownership-and-visibility), except that there are no grants:

| | Sees it, writes notes | Has the assistant or agent act | Changes title and visibility, closes it |
|---|---|---|---|
| Owner | yes | with the permission | yes |
| Member of the team (`team`), anybody signed in (`public`) | yes | with the permission | no |
| Super admin | once it is shared | with the permission | once it is shared |

"The permission" is READ and WRITE for the assistant, and for an agent on a machine CHAT_SESSIONS with the rest below and
the right to use that agent. It is always that of **the person who writes, answers or interrupts**, never the owner's. In a
shared session on a machine the others read without CHAT_SESSIONS. They all see and change the same files there.
Access is checked with every request, and about every two seconds for an open stream and for a turn that is going on for
somebody in a shared session: who lost it is cut off. Every change of the visibility, and who wrote, answered and
interrupted, is a `chat_audit` line in the log, without what was written.

A user can open one with every agent they see, and the agent has the tools there that it has in a
workflow: whoever may chat with an agent that writes to git repositories can have it do so.
A session names no `github_repositories`, and like a workflow step that names none it is not limited to some:
through a GitHub App the agent reaches **every repository the App's installation covers**, with the permissions
the agent has. Before you give somebody the role, limit the installation, or the agents they see.
Access is checked again with each message and each answer to a question, and once more when a message that
waited is sent. The user is not there then, so visibility, grants, team and what the settings say about roles are those of that moment, but which roles the
user has is known from their last request: one that was taken away or given since does not stop a message
that waits already. A turn that is going on in a session that is private and always was is not ended either. What the agent's
own policy forbids (`blocked_commands`, `reject_tool_kinds`) is refused without asking, everything else the
agent asks for is the user's decision.

## Ownership and visibility

Agents, data sources, library scripts and workflows are each `public`, `team`
or `private`, and owned by the user who created them (the token's `sub`). Every
response object — full and `view=summary` alike, and the workflow list —
carries `visibility`, `owner_id`, `owner_name`, `team_id`, `team_name` and
`can_edit` (computed for the caller). Create and update bodies accept an
optional `visibility` and, with `"team"`, an optional `team_id`; omitted on
create visibility defaults to `private` for a user, omitted on update it is
kept.

- **Private** resources are visible to their owner and to super admins only.
  To anyone else they do not exist: not listed, `404` by id, not offered to the
  chat agent or the management MCP tools, absent from the dynamic dispatcher's
  roster. A workflow's runs, traces, run data and approval cases follow the
  workflow's visibility — filtered in the Mongo query, so pages and totals count
  visible runs only, and a visibility or membership change applies at once.
- **Team** resources are visible to the members of one team (see below) as
  well. Members may *use* team agents, data sources and scripts in their
  workflows, and may *edit and run* team workflows. A team resource keeps its
  team when its owner leaves it; the owner still sees it, other leavers do not.
  `team_id` defaults to the caller's team (`422` without one); naming another
  team is `403` — except for a super admin, who may name any existing team
  (`422` if unknown, and `422` "team_id required" when they are in no team).
- **Editing** content is for the owner, a super admin, or — for team
  workflows — the team's members: `403` otherwise. **Deleting** and **changing
  visibility or team** is for the owner or a super admin only. Documents stored
  before ownership existed load as public and unowned, and stay editable by
  anyone with `WRITE`; narrowing one makes the caller its owner.
- **References** are checked on save (`422`). Scopes rank public > team >
  private, and a resource may only use what the caller can see and what is at
  least as widely visible as itself: a public resource uses public ones; a team
  resource uses public ones and its own team's; a private one uses public ones,
  its owner's team's, and its owner's private ones. Agent data source add-ons
  follow the same rules. Narrowing a resource (public → team → private, or to
  another team) is refused (`409`) while something it would break still uses
  it; a referrer the caller cannot see is not named.
- **Grants** open a team or private data source, agent or workflow to someone
  its visibility leaves out. They are stored on the resource (`grants`), so they
  can be listed and revoked there. A grant goes to a **user** — who then sees the
  resource and may use it in resources *private to them* (not team or public
  ones) — or to one **workflow**, which may use it whatever its scope while
  whoever edits it still cannot pick it anywhere else (e.g. team A's workflow
  calling team B's workflow or agent). What `access` means depends on the kind:
  - *data source*: `read` permits only operations that do not write
    (GET/HEAD/OPTIONS, GraphQL queries, BigQuery, or an operation marked
    `destructive: false`), `read_write` all of them. Enforced on save (`422`,
    workflow steps and agent add-ons alike) and when a workflow step runs,
    triggered runs included. Never lets the grantee edit the source.
  - *agent* / *workflow*: `read` is see, run and use; `read_write` also lets a
    user grantee edit it (not delete it, change its visibility or re-share
    it — it stays its owner's). A workflow grantee is use only (`read`; `422`
    otherwise).

  The owner, an admin of the resource's team, or a super admin grants and
  revokes; granting to someone who already holds a grant changes its level; a
  public resource, its owner, its team's members and a workflow already in
  scope need none (`409`). Revoking takes effect on the next save or run;
  deleting a workflow drops grants to it everywhere. Non-sharers never see the
  grant list — a user grantee sees `granted_access` on the resource. Pass
  `workflow_id` to `GET /datasources`, `/agents` or `/workflows` (and to
  `/datasources/{id}`, `/agents/{id}`) to also get what is granted to that
  workflow, each marked `granted_to_workflow`, when the caller can see it.
- **Super admins** are callers holding a role in `AUTH_SUPER_ADMIN_ROLES`
  (or, when that is empty, `AUTH_ADMIN_ROLES`), evaluated even when
  `AUTH_ENFORCE_PERMISSIONS` is off (in shadow mode every caller is *granted*
  every permission, which must not make every private resource visible). They
  work system-wide: every resource, team and run, whatever team they are in.
  ADMIN on its own (unsandboxed `python` steps) confers no visibility once
  `AUTH_SUPER_ADMIN_ROLES` is set. `/me` reports both: `is_admin` (ADMIN) and
  `is_super_admin`.
- **The management MCP static key** is nobody in particular: it sees and
  creates public resources only.
- **Without authentication** (`OAUTH_ENABLED=false`) there is no owner and all
  of this is a no-op. The platform itself — cron, Pub/Sub, webhooks, agent
  callbacks, the data sources MCP — likewise sees everything, so a triggered run
  of a private or team workflow resolves the resources it was saved with.
- **What an integration ships.** Its agents (`managed_by: integration:…`) and
  **integration workflows** (`integration` set: an integration's default
  workflows, any workflow using its step types such as `gbrain_*`, and every
  copy of them) are visible and editable only by users who may modify that
  integration, i.e. super admins — whatever their visibility or grants. Saving
  integration step types needs the same. See [Integration packs](integration-packs.md).
- **Script names** are unique within what one caller can see; ids stay global,
  so saving a name whose id belongs to a script you cannot see answers `409`
  ("id already taken") without saying whose.

## Teams

Teams live in carrier's own MongoDB (`teams`; membership on `users`), so they
work with any OIDC provider. Every authenticated caller is recorded in `users`
(name, email, last seen) — that is the list membership is managed from. A user
is in at most one team, or none, as a `member` or an `admin`; their team is
read on every request, so a change applies on their next one.

- **Super admin**: creates, renames and deletes teams (a team with resources
  shared with it cannot be deleted: `409`), and adds, moves (between teams),
  promotes and removes anyone.
- **Team admin** (`role: admin` in a team — a status only a super admin
  assigns, directly or through the login script): adds users who are in *no*
  team to their team as members (`409` for a user in another team — moving users
  between teams is a super admin's) and removes its members. Making, demoting or
  removing a team admin — themselves included — is a super admin's (`403`). Over
  the team's resources one extra right: changing the visibility of a resource
  shared with their team (not editing or deleting it).
- Everyone else: no user or team management; `GET /teams` shows their own team
  and its members.

The same operations are management MCP tools (and chat agent tools), with the
same rules: `who_am_i`, `list_teams`, `list_users`, `create_team`,
`rename_team`, `delete_team`, `set_team_member` (add a user to a team, or set
their role), `remove_team_member` and `set_resource_visibility` (public / team /
private, and which team, for a workflow, agent, data source or script). Grants
have three more: `list_resource_grants`, `grant_resource_access` (to a user or,
with `grantee_type="workflow"`, a workflow; `access` `read` or `read_write`;
granting again changes the level) and `revoke_resource_access` (by grantee or
grant id) — READ, WRITE and DELETE respectively, like their REST routes. Users
are named by email, name or id, teams by name or id; an ambiguous name is
answered with the candidates.

Membership can also be set automatically from the token by a
[login script](#login-script).

**User management** (for an admin screen):

| endpoint | who | what |
|---|---|---|
| `GET /users` | super admin: everyone; team admin: their team plus users in no team | `[{sub, name, email, team: {id, name, role} \| null, is_super_admin, roles, last_seen}]` (also the flat `team_id`, `team_name`, `team_role`) |
| `PUT /users/{sub}/team` | super admin | body `{team_id: string \| null, role: "member" \| "admin"}`: put the user in that team, or (`team_id: null`) in none. `404` for an unknown user or team. Not bound by the team-admin rules |
| `DELETE /users/{sub}` | super admin | `204`: forget the stored user and their membership. Their resources keep their owner id; if they call again they are recorded again, in no team |

`roles` and `is_super_admin` are what the user's most recent request was
authorized with — the effective roles, after any login script — recorded with
`last_seen` (at most once a minute per replica, at once when they change).
They are for display: every request is authorized from its own token.

## Approvals

A super admin can limit which approvals a user answers: `PUT /api/v1/users/{sub}/approvals` with `{"level": …}`.

| Level | Approvals |
|---|---|
| `all` (default) | Of every workflow the user sees |
| `team` | Of workflows of their team and their own, and those that name them |
| `personal` | Those that name them |
| `none` | None |

`approvers`, a list of emails or user ids on a workflow or on one step, names people. Somebody with a level
other than `all` cannot name themselves in a workflow that exists. The levels hold for data source cases and for
runs that wait at an approval step, in the UI, the API, the management MCP server and Slack, and lists and
counts show only what the user can answer.

As long as nobody is limited, nothing changes. Once somebody is, a decision has to come from a known
person: a click in Slack counts only when the Slack app may read the email of who clicked (scope
`users:read.email`) and a user of Carrier has it, and links that approve without a login are refused.

## Login script

A deployment can supply a JavaScript function that the backend runs when a user
logs in, to turn whatever its identity provider puts in a token — groups,
custom claims, an email domain — into carrier's roles, profile and team. No
code change, and nothing provider-specific in this repository.

```js
// Example: groups claim -> roles, department claim -> team.
function onLogin(ctx) {
  const groups = ctx.claims.groups || [];
  const result = {
    roles: groups.filter((g) => g.startsWith("carrier-")),
  };
  if (ctx.claims.department) {
    result.team = {
      name: ctx.claims.department,
      role: groups.includes("carrier-team-leads") ? "admin" : "member",
    };
  }
  return result;
}
```

Configure it inline with `AUTH_LOGIN_SCRIPT`, or as a file with
`AUTH_LOGIN_SCRIPT_PATH` (the Helm chart mounts `auth.loginScript` for you, see
[Deployment](deployment.md#login-script-in-helm)). It only runs with `OAUTH_ENABLED=true`.
With no script configured (and none [stored](#editing-the-login-script-at-runtime))
nothing changes: roles come from the token.

**Input.** `onLogin(ctx)` receives:

| field | value |
|---|---|
| `ctx.claims` | the validated token's claims (or the userinfo response, for opaque tokens) |
| `ctx.user` | the stored user — `{sub, name, email, team}` with `team` `{id, name, role}` or `null` — or `null` on a first login |
| `ctx.teams` | every existing team, `[{id, name}]` |

**Output.** An object; every field is optional. Returning nothing, `null` or
`{}` changes nothing.

| field | effect |
|---|---|
| `roles` | array of strings. *Replaces* the roles read from the token for the role mapping, so `AUTH_ACCESS_ROLES` … `AUTH_SUPER_ADMIN_ROLES` apply to these. `[]` means no roles; leave it out (or `null`) to keep the token's roles. Roles the token carries that are in `AUTH_DENY_ROLES` are kept regardless, so a script cannot map a customer onto staff roles |
| `name`, `email` | non-empty strings. Replace the stored profile and what `/me` reports |
| `team` | `null`: in no team. `{name, role}` or `{id, role}`: in that team, `role` `"member"` (default) or `"admin"`. Leave it out to keep the stored membership, so teams can still be managed by hand |

A team named by `name` (exact match) that does not exist yet is created: the
script is configuration written by whoever deploys carrier, as trusted as the
role settings themselves. A team named by an `id` that does not exist is
logged and leaves the membership unchanged. A script that returns `team`
*owns* membership: a manual change holds only until that user's next login.
The team-admin rules of the API (a team keeps at least one admin) do not bind
the script.

**When it runs.** There is no login endpoint; a "login" is the first request
with a token this replica has not seen. The script runs then, its profile and
team changes are written, and its decision is cached (keyed by a hash of the
token, bounded in size) until the token expires — or for five minutes for
tokens with no `exp`. Every later request with that token reuses the cached
roles; a new token (a refresh) is a new login. A caller whose resulting roles
grant no access is refused and nothing is written for them. The management MCP
static API key never runs the script and keeps its fixed permissions (never
ADMIN or SUPER_ADMIN).

**Failure.** If the script throws, exceeds `AUTH_LOGIN_SCRIPT_TIMEOUT_MS` or a
64 MiB heap, or returns anything outside the contract above (an unknown field
included, so a typo cannot silently do nothing), the error is logged and that
login proceeds exactly as with no script: the token's own roles, profile and
membership untouched. Nothing is granted that the token itself would not grant,
and nobody is locked out by a broken script — unless the token carries no
usable roles, in which case they get none. A failure is retried after 30
seconds rather than cached until the token expires. A script that cannot be
loaded at all (unreadable file, syntax error, no `onLogin` function) fails
startup.

**Sandbox.** The script runs in an embedded V8 isolate (`mini-racer`): no
network, filesystem, process or module access, a fresh isolate for every run so nothing carries over between logins, and
`onLogin` must return synchronously (a promise is an error).

### Editing the login script at runtime

Without `AUTH_LOGIN_SCRIPT` / `AUTH_LOGIN_SCRIPT_PATH`, a super admin can store
the script in MongoDB (`auth_settings` collection) and change it without a
redeploy. A configured script always wins and is read-only through the API.

| endpoint | what |
|---|---|
| `GET /auth/login-script` | `{source: "config" \| "db" \| "none", editable, script, timeout_ms, updated_at, updated_by, active, version}`. `active` is whether scripts run at all (`OAUTH_ENABLED`) |
| `PUT /auth/login-script` | body `{script: string \| null}`. The script must load and define `onLogin` (`400 {detail}` otherwise; at most 256 KiB). `null` or `""` disables it. `409` when `source` is `config`. Answers like `GET` |
| `POST /auth/login-script/test` | body `{script?, claims, sub?}`. A dry run that writes nothing: runs `script` (default: the active one) with `ctx.claims = claims`, `ctx.user` = the stored user `sub` (or `null`), `ctx.teams` = the real teams. Answers `{ok, result, error, duration_ms}` |

All three are for super admins only (`403`). The dry run's `result` is the
validated output — `roles`, `name`, `email`, `team` (`{id, name, role}` or
`null`) — plus `team_action` (`keep`, `clear`, `assign`, `create` for a team
named but not existing yet, `unknown_team` for an id that does not exist), and
what the caller would get: `effective_roles`, `permissions`, `is_super_admin`,
`admitted`.

Saving bumps a version on the stored document. The replica that saved drops
its cached login decisions at once; every other replica reads that version at
most every 3 seconds and recompiles only when it changed. Cached decisions are
keyed by version, so after a change every token's next request runs the new
script.
