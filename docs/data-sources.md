# Data Sources

A data source is a declarative definition of a remote HTTP or GraphQL API plus the named operations that can be invoked on it. Definitions live in MongoDB (`data_source_definitions`) and are managed through `/api/v1/datasources`, the chat assistant, or copilot_ui.

```yaml
id: github
name: GitHub
kind: http                       # http | graphql
base_url: https://api.github.com
auth:                            # secret values stored in the definition; API responses redact them
  type: bearer                   # bearer | basic | header | query | none
  token: <token value>           # basic: username/password; header: header_name/value; query: param_name/value
default_headers:
  Accept: application/vnd.github+json
timeout_seconds: 30
retries:
  attempts: 3
  backoff: 0.5
cache:
  ttl_seconds: 60                # 0 disables caching
operations:
  - name: list_repos
    method: GET
    path: /users/{params.owner}/repos
    params:
      - name: owner
        type: string
        required: true
    mapping: "[].{name: name, full_name: full_name}"   # JMESPath
    paginate:
      type: page                 # cursor | page | offset
      param: page
      max_pages: 5
  - name: repo_languages
    method: GET
    path: /repos/{list_repos.full_name}/languages      # DAG reference → fan-out
  - name: delete_repo
    method: DELETE                                     # gated: needs approval at run time
    path: /repos/{list_repos.full_name}
    destructive: true                                  # optional override; omit to let the verb decide
```

**DAG references.** Templates resolve `{params.<name>}` from the caller's inputs and `{<operation>.<field.path>}` from another operation of the same source. Field paths are JMESPath. The referenced operations form the dependency closure of the call: they run level by level with `asyncio.gather` and are memoised per request, so a diamond DAG calls each upstream exactly once. Unknown references, self-references and cycles are rejected at save time with HTTP 422.

**Fan-out.** When a referenced upstream result is an array, the dependent operation runs once per element (bounded by an `asyncio.Semaphore`) and returns `[{"<field>": <element value>, "result": <call result>}, ...]`. An operation may bind at most one array upstream; a second one raises at runtime.

**Pagination** runs before dependents see a result: `cursor` follows `cursor_path` (JMESPath) and sends it back as `param`; `page` sends a 1-based page number; `offset` sends the number of items already fetched. Looping stops on an empty page, a missing cursor, or `max_pages`. List pages are concatenated. When an operation has no `mapping`, set `items_path` (JMESPath to the items array in the raw page response) so pagination can detect an empty page and concatenate results — without it, a dict-shaped response never looks "empty" and looping silently runs to `max_pages`.

**Cache** is in-memory and keyed by `(source id, operation, resolved params, resolved upstream/fan-out refs)` — so an operation whose template binds an upstream operation's result gets a distinct cache entry per upstream value — with a monotonic-clock TTL. Expired entries are dropped on access and swept opportunistically once the cache grows past a size threshold. **Auth** env vars are read at execution time and merged over `default_headers`.

**Source system.** The statistics show sources of one system together. The system is found out from the kind and the host of `base_url`; the optional field `cluster` (at most 80 characters) names another one, and `"cluster": ""` in a `PUT` removes it.

**Query-string auth.** `{"type": "query", "param_name": "key", "secret_ref": "<gsm secret>"}` sends the secret as `?key=<value>` for APIs that take a key nowhere else (Google Static Maps rejects `X-Goog-Api-Key`). It supports `value`, `from_config`, `secret_ref` and `secret_enc` like the other secret-bearing types, is host-bound the same way (`bound_host`, `SECRET_HOST_BINDINGS`), is redacted by the REST API, and always wins over an operation param of the same name. Because the secret is part of the URL, the value of `param_name` (and of `key`, `api_key`, `token`, `signature`, ...) is scrubbed from the `httpx` request log line, from `HTTPStatusError` messages that become step errors, and from retry warnings. The probe and schema-import endpoints do not send it.

**GraphQL errors.** GraphQL reports failures in `errors`, usually with HTTP status 200. When such a response has no data (`data` is missing, null, or null in every field), the call fails with the server's messages, like an HTTP error; it is not retried. With partial data the result is the data and the errors are only logged as a warning. An operation that wants to judge for itself keeps them in its result: either without a `mapping`, or with one that names them, e.g. `{rows: data.rows, errors: errors}`. Then the call never fails because of them.

**Binary responses.** A response whose `content-type` is not JSON or text (`image/png`, `application/pdf`, ...) becomes one record, written to the stream like any other result (a `shape: value` DataRef): `{"__binary__": true, "content_type": "image/png", "bytes": N, "sha256": "...", "data_base64": "..."}`. Bodies over 20 MiB (or ¾ of `max_result_bytes`) are refused. A `python` step decodes `data_base64`; the run state only holds the DataRef with a capped preview. Through the MCP endpoint an `image/*` record is returned as MCP image content plus a metadata text block, so an agent sees the picture; other binary types return metadata only.

**MCP endpoint.** Every `<source> x <operation>` pair is exposed as an MCP tool `ds_<source_id>_<operation>` on a streamable-http server mounted at `/mcp/datasources`. The tool's input schema contains the operation's declared `params` only — upstream dependencies stay invisible. The backend registers this as the `datasources` MCP integration, so agents pick the tools up automatically; the server is connected lazily in the background after startup and re-published on every CRUD change (`MCP_DATASOURCES_ENABLED`, `MCP_DATASOURCES_URL`, `MCP_DATASOURCES_API_KEY`). A result up to 64 KiB is returned as data; a larger or truncated one returns a summary with a sample and asks the caller to narrow the request.

**Workflow step.** The same executor is reachable from a workflow:

```yaml
- id: fetch_repos
  type: data_source
  source: github
  operation: list_repos
  params:
    owner: "{repo_owner}"
  output_key: repos
```

Errors are captured as `{"error": "..."}` under `output_key` so the next step can react.

## Deletion approvals

A workflow author writes a delete operation by hand; a workflow *run* executes it against real data, sometimes against a row count nobody predicted. Every destructive data-source call is therefore held until somebody approves it.

**What counts as destructive.** `DELETE` by default — the same verb the UI already paints red on the risk badge. An operation may override that with `destructive: true` (gates a `POST /purge`) or `destructive: false` (frees a `DELETE` that only clears a cache). GraphQL operations carry no method and are gated only when they say so.

**What happens.** The call is *previewed* instead of made: the dependency closure runs for real — those reads are what name the targets — and the destructive operation alone is held back, its request URLs rendered but never sent. That yields the number the whole feature turns on, `affected_rows`. A row is written to the `approvals` collection carrying the data source, the operation, the endpoint, the caller's inputs, the row count and a sample of the targets.

A preview that matches nothing (`affected_rows == 0`) runs unattended: asking someone to approve a no-op only teaches them to click Approve.

**Where it waits.** A `data_source` step raises a `datasource_approval` interrupt, so the run parks at `waiting_approval` and leaves memory — every surface that already resumes an approval resumes this one. An agent's MCP tool call has no checkpoint to interrupt into, so it blocks and polls (`APPROVAL_WAIT_TIMEOUT_SECONDS`); to the agent it looks like a slow tool. Either way the case is announced in `SLACK_APPROVALS_CHANNEL` with Approve / Reject buttons, and always appears in copilot_ui's Approvals panel. Without a Slack channel configured the gate still holds — copilot_ui is simply the only place to answer.

**Try run** is the one surface where the approver is already present: a person in the data-source editor, one click from deleting whatever the operation points at. Blocking that on a Slack round trip would make a delete endpoint untestable, so the gate is a two-step instead. The first `POST /datasources/try-operation` previews and refuses, answering `status: "confirmation_required"` with the row count and a sample of the targets; the editor puts that in front of the operator, and the retry carries `confirm_destructive: true` and runs.

That is a self-approval, and it is recorded as one — `surface: "try_run"`, decided by whoever clicked. Such cases stay in the audit trail and are **excluded from the decision history**, so an author cannot assemble the streak that grants the meta-LLM autonomy over their own delete by clicking Try run ten times.

**The meta-LLM.** Once a workflow has decided this operation before, and the workflow has `use_meta_llm` on, the meta-LLM reads that history and says what it would do. The recommendation rides on the Slack message and the approval panel; it does not decide, and it is stored on the case next to the human answer.

When the last `APPROVAL_AUTO_DECIDE_THRESHOLD` (default 10) decided cases on the same **workflow + data source + operation** all went the same way, the meta-LLM decides the next one itself — at that point asking again is asking a question whose answer is on record ten times over. Three limits keep that honest:

- Only decisions a *person* made extend a streak. The model reading its own output back as evidence would ratchet one early mistake into standing policy.
- A model that disagrees with the streak hands the case back to a human rather than either answer winning by default.
- An autonomous decision is announced with a countdown, not silently: until `APPROVAL_VETO_WINDOW_SECONDS` elapses anyone can cancel it from Slack or the UI.

Trust is scoped per workflow. Ten approvals earned in a nightly-cleanup workflow grant nothing to a delete operation in a workflow somebody wrote this morning.

**API.** `GET /api/v1/approvals` (the queue and the history), `GET /api/v1/approvals/pending/count`, `GET /api/v1/approvals/history?workflow_id=&datasource_id=&operation=` (past decisions plus the streak), `POST /api/v1/approvals/{id}/decide`, `POST /api/v1/approvals/{id}/veto`. Set `APPROVALS_ENABLED=false` to restore unattended deletes.
