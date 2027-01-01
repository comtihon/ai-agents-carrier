# AI Agents Carrier

![AI Agents Carrier: a workflow on the flight deck, carrier-bridge on the bridge, acp-web-proxy on the mast, and pi, Codex and Claude agents taking off](docs/images/carrier.jpg)

**A software factory, an AI orchestration platform and a workflow automation engine in one.**

A bug report comes in, a build breaks, a ticket lands in the backlog. Carrier
catches the event, gives an AI agent the context it needs, lets it do the work
(investigate, write the fix, open the pull request) and asks a person to
approve before anything important happens. You describe the steps once as a
workflow; carrier runs it every time the event happens.

Agents run where you want them: in your Kubernetes cluster, in Docker, or on a
developer's own laptop with the Claude Code, Codex or Gemini CLI they already
use.

📖 **Documentation:** [ai-agents-carrier.readthedocs.io](https://ai-agents-carrier.readthedocs.io)

## Three things in one

**Software factory.** A task or an event goes in, checked work comes out. A
[team of agents](https://ai-agents-carrier.readthedocs.io/en/latest/nodes/#dynamic)
plans the job and works on it in parallel, other agents review the result, and
carrier waits for the checks of the pull request. When the agents are stuck, a
person gets the question and the work goes on after the answer.

**AI orchestration platform.** Claude Code, Codex, pi, Gemini CLI or a direct
LLM call, in Kubernetes, in Docker or on your own machines. Carrier hands out
the work within concurrency limits, parks it when a usage limit is reached and
resumes it afterwards, and controls what each agent may see and do.

**Workflow automation engine.** Triggers, data sources, scripts, HTTP calls,
branches, parallel steps and approvals, drawn on a canvas or written in YAML.
A workflow does not need an agent at all.

Use one of them or all three: they share the same workflows, runs and access
control.

## Ecosystem

| Project | What it is |
|---|---|
| **[ai-agents-carrier](https://github.com/comtihon/ai-agents-carrier)** (this repo) | The backend: runs workflows, schedules agents, stores runs, handles approvals and access control. |
| **[carrier-bridge](https://github.com/comtihon/carrier-bridge)** | The web UI: draw workflows on a canvas, manage agents and data sources, watch runs, answer approvals, chat with the built-in assistant. |
| **[acp-web-proxy](https://github.com/comtihon/acp-web-proxy)** | Connects a coding agent (Claude Code, Codex, pi, Gemini CLI) to carrier over the network, from a pod, a VM or a laptop behind NAT. |
| [pi-cloud-agent](https://github.com/comtihon/pi-cloud-agent) | The default agent carrier starts in its own runtimes (local, Docker, Kubernetes). |

## Use cases

**Sentry → carrier → bugs fixed automatically.**
A new Sentry issue starts a workflow. An agent reads the stack trace and the
code, writes a fix and opens a pull request; after a reviewer approves, carrier
links the PR to the issue and marks it resolved in the next release.

**GitHub → carrier → failed builds fixed automatically.**
A failed CI run calls carrier's webhook. An agent checks out the branch, reads
the logs, fixes the test or the code and pushes a commit, with a GitHub App
token scoped to just that repository.

**Jira → carrier → tickets done automatically.**
A ticket moved to "Ready for AI" (or picked up on a schedule) starts a
workflow. An agent implements it, opens a pull request, comments the link on
the ticket and moves it to review.

The same building blocks cover your own cases: anything that can send a
webhook, publish a Pub/Sub message or run on a schedule can start an agent.

## Capabilities

- **Workflows** in YAML or in the visual editor: LLM calls, tool calls,
  Python steps, HTTP requests, branching, parallel branches and child
  workflows.
- **Triggers**: Sentry issues, webhooks (GitHub, Jira, anything else), cron
  schedules and Google Cloud Pub/Sub.
- **Agents anywhere**: local process, Docker or Kubernetes, or runners on
  developers' machines with usage and concurrency limits per agent.
- **Human in the loop**: approval gates in the UI or in Slack, plus approvals
  before risky data-source changes.
- **Sentry integration**: start on new issues; comment, assign, resolve or link
  pull requests to them.
- **GitHub integration**: GitHub App with short-lived tokens narrowed to the
  repositories a step needs; GitHub MCP for agents.
- **Any MCP server**: Jira, GitHub, your own; carrier also exposes its own
  management MCP so assistants can build and run workflows.
- **Shared memory with gbrain**: agents read the company's knowledge base and,
  where allowed, write back what they learn.
- **OIDC sign-in**: works with any OIDC provider (Zitadel, Pocket ID, …), for
  people and for machine clients.
- **Role-based access**: roles, teams, per-object ownership and grants, and a
  login script for custom rules.
- **Any LLM**: Anthropic, OpenAI, Google, or any OpenAI-compatible endpoint
  such as Ollama.
- **Production-ready deployment**: Helm chart, zero-secret setup on GKE with
  Workload Identity and Cloud KMS, step outputs in Google Cloud Storage.

## Get started

```bash
docker compose up -d mongodb     # MongoDB
cat > .env <<'ENV'
LLM_PROVIDER=anthropic
ANTHROPIC_API_KEY=<your key>
ENV
cargo run -p carrier-server -- serve    # http://localhost:8000
```

Coming from the Python version? See
[Moving to the Rust version](docs/migration-to-rust.md).

Then point [carrier-bridge](https://github.com/comtihon/carrier-bridge) at it.
Configuration, workflow reference, deployment and the API are in the
[documentation](https://ai-agents-carrier.readthedocs.io).

## License

See [LICENSE](LICENSE).
