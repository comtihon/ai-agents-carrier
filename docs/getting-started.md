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

## Run the published image

```yaml
# docker-compose.yml
services:
  carrier:
    image: ghcr.io/comtihon/ai-agents-carrier:v2.0.0
    restart: unless-stopped
    env_file: carrier.env
    environment:
      MONGODB_URI: mongodb://mongodb:27017
      WORKFLOW_BACKEND: mongodb
    ports: ["127.0.0.1:8000:8000"]
    depends_on: [mongodb]
  mongodb:
    image: mongo:8
    restart: unless-stopped
    volumes: ["mongodb_data:/data/db"]
volumes:
  mongodb_data:
```

`carrier.env` holds the rest, at least `LLM_PROVIDER` and the key of that provider.

- **`WORKFLOW_BACKEND: mongodb`** keeps workflows in MongoDB. We recommend it.
- To keep them [as files](integration-packs.md#workflow-backends) instead, remove that line
  and mount a volume at `/app/graphs`: `volumes: ["graphs:/app/graphs"]`, and `graphs:` under
  the top-level `volumes`. You can also mount a directory of the host; user 10001 must be able
  to write to it (`sudo chown 10001:10001 graphs`). Without a mount, the files are lost when
  the container is replaced.
- Without [sign-in and permissions](access-control.md) everybody who reaches the port may do
  everything. Set them up before you publish it.

Next: connect GitHub with your own GitHub App, so carrier reacts to pull
requests, checks and issues: [Set up GitHub, step by step](github-setup.md).
