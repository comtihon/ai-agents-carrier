# Autoclean

Autoclean deletes scripts, agents and runs nobody needs any more. It is **off**
until a super admin sets a rule. The system workflow *Autoclean* applies the
rules every six hours.

## Rules

The value of `GET` and `PUT /api/v1/settings/autoclean`:

```json
{
  "scripts": {"mode": "unreferenced", "days": 90},
  "agents": {"mode": "both", "days": 90},
  "runs": {
    "enabled": true,
    "combine": "and",
    "keep_latest": 20,
    "successful": true,
    "failed": false,
    "older_than": {"value": 30, "unit": "days"}
  }
}
```

Scripts and agents have a `mode`:

| Mode | Deletes |
|---|---|
| `disabled` | nothing |
| `unused` | what was not used for `days` days |
| `unreferenced` | what is in no workflow, and was not changed for 7 days |
| `both` | what is both |

An item whose last use is not known never counts as unused. Its number is in
the preview.

Runs are deleted when every condition that is set holds (`and`), or one of them
(`or`). `keep_latest` counts ended runs per workflow. Those are kept whatever
else holds, also with `or`.

`POST /api/v1/autoclean/preview` takes the same document and answers what it
would delete now, without storing or deleting anything.

## What is never deleted

* anything pinned (`PUT /api/v1/autoclean/pins/{kind}/{id}`, where the kind is
  `script`, `agent` or `run`);
* scripts and agents that come with carrier, an integration or a
  [definition repository](definition-repos.md), and ones an unfinished run, a
  data source, an unpublished draft of a workflow, or a setting names;
* runs that are running or waiting, have an undecided approval, ended within
  the last hour, or were started by, or started, a run that has not ended.

Right before each deletion a run is checked again, and a script or agent must be
unchanged and not pinned. When a workflow, pin, approval,
unfinished run or the recorded usage cannot be read, the pass ends before it
deletes anything.

## Trash and log

Scripts and agents stay in a trash for 30 days, from where they can be
restored; a restored item is pinned. **Runs are deleted for good.** The log
names every deleted script and agent with the reason, and counts the runs per
workflow. It is kept for a year.
