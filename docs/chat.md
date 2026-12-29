# Chat

The web UI has an assistant that builds workflows, starts and explains runs, and uses the tools of
the deployment. Everything it does, it does with the permissions of whoever chats. The routes and
events are in the [API reference](api.md#chat).

Super admins set how it works under **Administration > General**, or with `PUT /api/v1/settings/chat`.
Nothing has to be set: the default model of the deployment then answers everybody, without caps.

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
at 100% it finishes the answer it is at and takes no new message before the period ends.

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
