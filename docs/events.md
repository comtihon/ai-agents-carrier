# Events

An event is a Google Cloud Pub/Sub topic a workflow can be triggered by. Definitions live in MongoDB (`event_definitions`) and are managed through `/api/v1/events`, the chat assistant, or copilot_ui.

```yaml
id: orders-events
name: Order events
description: Shop orders
topic: orders                    # short name, or projects/<p>/topics/orders
subscription: ""                 # blank: created on first use and saved back here
project_id: ""                   # blank: the backend-wide PUBSUB_PROJECT_ID
event_schema:                    # blank: every message starts a run
  type: object
  required: [order_id]
  properties:
    order_id: { type: string }
```

An event carries no base URL, credentials or operations — it is not called, it is subscribed to. `pubsub` trigger steps point at one with `event: <id>` instead of repeating the topic, schema and subscription in every workflow; see [`pubsub` — Google Cloud Pub/Sub trigger](workflows.md#pubsub-google-cloud-pubsub-trigger).

**Names are checked.** `POST /api/v1/events` answers `409` when another event already uses the name, so the UI can offer to overwrite that one instead of quietly creating a second event nobody can tell apart. `PUT` is the overwrite.

**Events used to be data sources** with `kind: "pubsub"`. Creating one that way is now a `422`; `scripts/migrations/2026-08-19_move_pubsub_datasources_to_events.py` moves any that already exist (ids are preserved, so `datasource:` references keep resolving). Run it with `--apply` after deploying.
