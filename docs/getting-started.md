# Getting started

Needs Rust 1.95 or newer, and `python3` for `python` steps.

```bash
docker compose up -d mongodb     # MongoDB
cat > .env <<'ENV'
LLM_PROVIDER=anthropic
ANTHROPIC_API_KEY=<your key>
ENV
cargo run -p carrier-server -- serve    # http://localhost:8000
```

Every setting is an environment variable (or a line in `.env`); see
[Configuration](configuration.md). API at `http://localhost:8000`. Health check: `GET /health`.

`carrier check` (`cargo run -p carrier-server -- check`) reads the configuration
and every stored workflow and prints what is wrong with them.

The script sandbox needs Linux on x86_64. On another system, run `python` steps
with `sandbox_runtime: docker`, or run carrier itself in Docker:

```bash
docker build -t carrier .
docker run --rm -p 8000:8000 --env-file .env carrier
```

Next: connect GitHub with your own GitHub App, so carrier reacts to pull
requests, checks and issues: [Set up GitHub, step by step](github-setup.md).
