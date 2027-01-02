# Chat

The web UI has an assistant that builds workflows, starts and explains runs, and uses the tools of
the deployment. Everything it does, it does with the permissions of whoever chats. The routes and
events are in the [API reference](api.md#chat).

It is there when the deployment has it on: `CHAT_ENABLED=true`, see
[Configuration](configuration.md#chat). Whoever has the permission WRITE can use it.

Super admins set how it works under **Administration > General**, or with `PUT /api/v1/settings/chat`.
Nothing has to be set: the default model of the deployment then answers everybody, without caps.

## Upgrading: the chat is off by default {#upgrade-chat-enabled}

Before `CHAT_ENABLED` the chat was always on. Now it is **off** unless the deployment sets it: `/chat`, `/copilotkit`
and `/chat2` answer 503, and `GET /api/v1/chat2/capabilities` lists no features. To keep it, set `CHAT_ENABLED=true`
before you upgrade. Conversations, drafts and settings are kept either way.

With chat sessions on machines (`CHAT_SESSIONS_ENABLED=true`) set both: that one alone does nothing now.

## Sessions

A chat is a session: the user writes, without choosing an agent, and the assistant answers. The answer is made in
Carrier and not in the request of a client, so it goes on when the browser is closed, and every client that looks
sees the same. The routes are `/chat2`, see the [API reference](api.md#chat-sessions). A session belongs to whoever
began it, and is private unless they [share it](#shared-sessions).

Carrier may be restarted in the middle of an answer. What was written so far stays, a notice says what happened, and the
assistant goes on. A tool call that was under way is **not** run again: the model is told that its result is
not known, and can look. An answer that is interrupted so six times is given up.

An interrupt ends the answer. A tool that runs at that moment goes on to its end, because a change must not stop half way.

A question of the assistant waits for as long as it takes, also over restarts. Another message instead of an answer
calls it off.

## Shared sessions

The owner of a session can open it to their **team** or to everybody who can sign in (**public**), and take that back.
What was written before becomes visible as well. Everybody it is open to sees live who wrote what, may write to the
assistant as far as they may chat at all, and may write **notes**.

- **A note is for the people only.** It is never given to the assistant or to an agent: not with a later message, not
  after a restart, not in the title, and not to the work the assistant starts. Its text is not logged either. To hand one
  over, send it as a message.
- **The assistant works for whoever wrote the message** it answers: with their permissions, tools, agents, rules and
  caps, and on their bill; never with those of the owner. Each message is an answer of its own, in the order they came.
  Everybody in the session sees what it finds, also what only its writer could have looked up.
- It is told who wrote each message once there is more than one author. Carrier says so next to the message, and neither
  a text nor the name somebody gave themselves can pass for that.
- **Its questions** are answered by the person it asks. Anybody else can write a message instead, which waits its turn.
- **Work** belongs to who asked for it. The others see its plan and what came of it, but may open, stop or answer it only
  as far as they may do so with the run itself. What came of it is told with the rights of who asked for it.
- **Drafts** are shown only to the person they belong to.
- A message that cannot be sent, for a cap or because its writer may not chat any more, does not hold up the others: it is
  marked as not sent, with a notice.
- **Who loses access** (the session is private again, they left the team, their role is gone) loses it at once, in streams
  that are open as well. An answer being made for them ends within a few seconds. Work they had started goes on: it is a
  run of theirs.

What one person writes is read by the model when it answers the next. It is told not to do what an earlier message of
somebody else asks for, but a model can be talked into things: do not open a session to people you would not let write
instructions for an assistant that then works with your rights.

**When you update:** who answered is stored as `{id, name}` since sessions can be shared, for private ones too. Before it
was only the id. Carrier reads both, but a version from before cannot open the part of a session with a permission that a
newer one got answered. So do not let both versions run side by side for long, and expect such sessions to fail to open
after going back to an older version.

## Work

The assistant decides with each message what it is. A question it answers itself, with its reading tools if it needs
them. When something is to be made, changed or researched at length, it has agents do it (`start_work`). When it
cannot tell, it asks. Nobody has to choose an agent.

Work is a run of a workflow with one [`dynamic` step](nodes.md#dynamic): that plans the jobs and picks an agent for each, out
of all the agents the user may use, or those they name. It is started as the user who wrote the message, with their
rights at that time, and has the budgets and limits of every run. It belongs to a workflow of
that user, `chat-work-…`, which Carrier keeps for them: it is private, read-only and cannot be shared, duplicated or
deleted, and nothing else starts it: no trigger, no other workflow, and neither the user nor a tool by hand. So only its user and super admins see its runs. What a work is to do is
in its run, not in the workflow. Ids that begin like this are reserved; a workflow somebody else has there from
before is replaced with the first work of the user.

The assistant names the **repositories** the work may change. What the agents can do through Carrier's GitHub App is
limited to those. When none is named, all access to git hosts that Carrier gives them is read-only ([`github_read_only`](nodes.md#dynamic-github-read-only)), for every
job and for as long as the run exists. This limits nothing else: a data source, an MCP server or a connected machine
with credentials of its own can do what those allow.

- **The plan** of the session has one item for each work, and its jobs below that. It follows the run about once a second,
  also after a restart.
- **Questions and approvals** of the run come up in the chat, and the run waits. They can be answered there, on the page
  of the run or wherever else Carrier asks; one answer settles all of them. The user can go on writing meanwhile.
  The assistant can pass on an answer to the question it was shown, and that the user refuses something. It cannot
  approve: that takes the user, signed in, in the chat or on the page of the run. A link in a message does not do it.
- **The result** is told by the assistant as soon as it is free, once, also when Carrier restarts in between. While it
  tells it, it can only look at runs: what agents wrote can start nothing. When the work ended and no agent did
  anything for it, when no job was finished, or when the agents could not go on (they need a person, a change in files
  they may not push, or something outside the work is in the way), that is what it says, whatever the planner claims.
- **Running work** can be asked about and stopped (`stop_work`), and the assistant can pass on an answer (`answer_work`). It
  cannot be changed otherwise. More on finished work is a new run, which is given the earlier result. Only the user can
  start a run again, on its page: the assistant's `retry_run` and `restart_from_step` refuse work, as `approve_run` and
  `reject_run` do.
- **Closing the session** does not stop its runs, but they ask and tell nothing there any more, and its
  plan stays as it was: a run that waits for an answer is answered or ended on its page. Nor does a session follow a run that
  is started again on its page after it ended.

`work` in the settings of the chat:

| Field | Default | Means |
|---|---|---|
| `max_running` | 3 | Works of one session at the same time, at most 20. 0: the assistant starts none. |
| `approve_plan` | `false` | The plan waits until the user approves it, and so does every change of it (`automation: plan`). |

Work needs the permission WRITE and, if there is a list of [allowed tools](#allowed-tools), the group `runs`. It is there
in sessions only, not in `/chat`.

## What answers

| `engine` | Answers |
|---|---|
| `{"kind": "llm", "provider": "…", "model": "…"}` | A model of a configured provider. Left-out parts are the deployment's default. |
| `{"kind": "agent", "agent_id": "…"}` | An [agent definition](agents.md), where it says it runs. |
| `{"kind": "runtime", "runner_id": "…", "acp_agent": "…", "model": "…"}` | An agent on a connected machine; `pool_id` instead of `runner_id`: on whichever machine of the pool is free. |

A team can have another `engine` than the rest.

An agent is asked like a model: it gets the conversation and the list of tools, and Carrier runs the
tools it asks for. Its own MCP servers, data sources, storage and shared memory are not given to it in the
chat, because they would not be limited to what the user may see. An agent on a connected machine still
has what that machine gives every agent there, such as its files and its shell: choose a machine on
which that is harmless for everybody who chats.

An agent that answers takes a place among the tasks the agent and its machine may do at once, like a step of
a run. When none is free within a minute, or the machine is not connected, the user is told to
try again later.

## Allowed tools

`tools` of a team or a user lists what the chat may use for them: groups or single tools, as
`GET /api/v1/chat/tools` names them. The list of a user replaces that of their team. No list means
everything, an empty one nothing. A tool that is not allowed is neither offered to the model nor run
when the model asks for it anyway.

| Group | Tools |
|---|---|
| `workflows`, `runs`, `agents`, `scripts`, … | Carrier's own, by what they are about |
| `datasource_operations` | Every data source operation the user may use |
| `gbrain` | Reading the [shared memory](gbrain.md#the-chat) |
| `mcp:<server>` | The tools of one MCP server |
| `cli:<program>` | A program an agent that answers may have |

## Caps

`caps` of a team or a user limit `tokens`, `cost_usd` and `messages` per `day` or `month` (UTC). What is
left out is not limited. The caps of the user and of their team both apply. From 80% on the chat warns;
at 100% it finishes the answer it is at and takes no new message before the period ends. In a session the warning
is a notice, once per period when 80% is reached. A message that was accepted and waited while the cap was
used up is kept, and sent when its user writes again after the period ended. The result of [work](#work) is no message: a cap of
`messages` does not hold it back, one of `tokens` or `cost_usd` does, in the same way.

Cost is what the API of the model reports, else an estimate from `prices` (US dollars per million
tokens). A model in neither counts no cost, which `GET /api/v1/chat/usage/all` marks as `cost_incomplete`. For
subscriptions the estimate is what the same tokens would cost over the API.

An answer of a model whose connection was closed before its end does not count its tokens, since the
model reports them last; its message counts.

Tokens are counted with the rest of the [statistics](statistics.md), but only for the person and their team.

## Drafts

The chat never changes a live workflow. What it creates or updates goes into a draft that only its user
sees, and goes live when they publish it. All checks of a normal save are made then, and Carrier
asks first when somebody else changed the live workflow meanwhile. Deleting a workflow, and changes of
scripts, agents and data sources, are not drafted.
