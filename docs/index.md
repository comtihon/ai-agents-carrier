# AI Agents Carrier documentation

![AI Agents Carrier logo](images/carrier-logo.png){ align=right width="160" }

AI Agents Carrier runs AI coding agents on your engineering events. A workflow,
written in YAML or drawn in [carrier-bridge](https://github.com/comtihon/carrier-bridge),
starts on a trigger (a Sentry issue, a webhook, a cron schedule, a Pub/Sub
message), gathers context, hands the work to an agent and waits for a human to
approve the result where you want one.

What the product does and why is on the
[project page on GitHub](https://github.com/comtihon/ai-agents-carrier#readme).
These pages are the reference for running and configuring it.

![AI Agents Carrier: a workflow on the flight deck and agents taking off](images/carrier.jpg)

## Where to start

| You want to | Read |
|---|---|
| Run carrier locally | [Getting started](getting-started.md) |
| See every environment variable | [Configuration](configuration.md) |
| Write a workflow | [Workflows](workflows.md), [Node reference](nodes.md) |
| Register agents, connect machines as runners | [Agents and runners](agents.md) |
| Connect GitHub (your own GitHub App) | [Set up GitHub, step by step](github-setup.md) |
| Call external APIs from workflows | [Data sources](data-sources.md), [Events](events.md) |
| Give agents tools | [MCP integrations](mcp-integrations.md), [Sentry](sentry.md), [GitHub](github.md), [Shared memory (gbrain)](gbrain.md), [Add-ons](add-ons.md) |
| Control who can do what | [Access control](access-control.md) |
| Deploy to Kubernetes | [Deployment (Helm)](deployment.md) |
| Upgrade from the Python version | [Moving to the Rust version](migration-to-rust.md) |
| Call the REST API | [API reference](api.md) |
