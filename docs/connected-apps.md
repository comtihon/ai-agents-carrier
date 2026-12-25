# Connected apps

An app such as Immich can use carrier's agents without a carrier user, API key
or webhook made by hand. It gets a credential of its own that starts a fixed
list of workflows with a fixed list of agents and sees nothing but its own
runs.

Carrier never calls the app. The app starts a run and asks for its result, so
it can sit behind NAT and needs no entry in carrier's outbound allowlist.

## Connecting Immich

Needs `UI_BASE_URL` (the address of Carrier Bridge) and at least one ACP agent
on a [machine or in a runtime pool](acp-agents.md).

1. In Immich, open **Administration → Carrier**, enter the address of carrier
   or of Carrier Bridge and press **Connect**. Immich shows a six-digit number
   and a link to Carrier Bridge.
2. The link opens a dialog in Carrier Bridge with the same number, the address
   of the app and where the request came from. Choose the agents the app may
   use and approve. A signed-in user with WRITE can do this.
3. Immich fetches its credential once, over a poll token that never left its
   server. The number and the link give access to nothing.

Without a browser that reaches both, make a key in Carrier Bridge under
**Administration → Apps → Create connection key** and paste it in Immich. It
works once and for one hour.

## What carrier creates

For each agent you choose, carrier makes a copy that runs on the same machine
and account but has no tools, add-ons, data sources, shared memory or settings
of the machine's user. It also makes the workflows the app needs. For Immich:

| Workflow | Does |
|---|---|
| `<app id>-photo` | shows a photo to an agent, which returns the text in it, a description and tags |
| `<app id>-chat` | gives an agent the conversation, and returns a reply and the actions it proposes; Immich checks and carries them out as the user who chats |

They belong to the approver and are private. You can edit them, and allow the
app further workflows and agents under **Administration → Apps**. Those keep
their own tools and secrets while the app decides what they are asked, so add
only what the app's users may use.

A workflow for an app reads what the app sent from the state key `input`, and
pictures from `{input.images}` (see `images` in the [node reference](nodes.md#agent)).
What its steps wrote to the state is the result. A run that waits for a person
counts as failed, because the app has nobody in carrier.

## What stays in carrier

The approver and super admins can open the runs of an app, with everything the
app sent as text: for Immich that includes chat messages, album names and file
names. The workflows keep their last 50 runs. Pictures are not part of a run;
they are deleted when the app has fetched the result, after 24 hours at the
latest.

## Ending it

**Disconnect** in the app or in Carrier Bridge ends the credential at once and
deletes the copies and workflows. An app can replace its credential itself; the
old one works until the new one is used for the first time.
