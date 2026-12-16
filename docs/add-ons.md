# Add-ons

## Slack approvals

Set `SLACK_BOT_TOKEN`, `SLACK_SIGNING_SECRET`, and `SLACK_APPROVALS_CHANNEL` to send approval requests to a Slack channel. The `human_approval` step's `notify` block targets Slack via webhook or the bot token.

## LangSmith tracing

Set `LANGCHAIN_TRACING_V2=true` and `LANGCHAIN_API_KEY` to send all LLM calls to LangSmith. The LangSmith run URL is included in the run trace response (`GET /runs/{id}/trace`).

## OpenHands code execution

Set `OPENHANDS_BASE_URL` and `OPENHANDS_API_KEY` (set `OPENHANDS_MOCK_MODE=false`) to enable the `execute` step type, which delegates coding tasks to an OpenHands instance.

## Custom LLM providers

`LLM_INTEGRATIONS` accepts a JSON array of OpenAI-compatible endpoints:

```bash
LLM_INTEGRATIONS='[{"name":"ollama","base_url":"http://localhost:11434/v1","default_model":"llama3","api_key_env":"OLLAMA_API_KEY"}]'
LLM_PROVIDER=ollama
```

Any entry can be referenced by name in workflow steps via `llm_provider: ollama`.
