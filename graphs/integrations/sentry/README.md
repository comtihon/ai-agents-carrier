# Sentry workflow pack

carrier's default workflows for the [Sentry integration](../../../docs/sentry.md).
They are created **disabled** the first time Sentry is configured (settings
saved in the UI, or at startup when the deployment configures it); a super
admin turns on the ones they want. Edit them freely; **Recreate default
workflows** resets them to these files (keeping on/off), and a **duplicate**
is never touched by it. See `docs/integration-packs.md` for the mechanism.

| default_key | trigger | what it runs |
|---|---|---|
| `fix-pr` | `sentry_trigger` `created`, `unresolved`; levels `error`, `fatal`; every project | latest event → agent fixes it with a pull request → PR link (`link_pr`) or the reason there is none (`comment`) on the issue |

The workflows use only the built-in agent `carrier-default`, so they need no
agent definition of their own. A default workflow has no owner, so the agent
runs inside carrier on its configured LLM (see `app/application/default_agent.py`).
It gets GitHub through the `github` server of `MCP_INTEGRATIONS` when the
carrier has one. To aim it at your own runner or narrow it to some
repositories, edit the `fix` step (`runtime`, `github_repositories`) or
duplicate the workflow first so a recreate keeps your changes.
