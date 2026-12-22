# Getting started

```bash
docker-compose up -d             # MongoDB
pip install -e ".[dev]"
cat > .env <<'ENV'
LLM_PROVIDER=anthropic
ANTHROPIC_API_KEY=<your key>
ENV
uvicorn app.main:app --reload    # http://localhost:8000
```

Every setting is an environment variable (or a line in `.env`); see
[Configuration](configuration.md). API at `http://localhost:8000`. Health check: `GET /health`.

Next: connect GitHub with your own GitHub App, so carrier reacts to pull
requests, checks and issues: [Set up GitHub, step by step](github-setup.md).
