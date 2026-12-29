# syntax=docker/dockerfile:1
# ai-agents-carrier — two images from one file.
#
#   slim (default)  the backend alone. Agent steps use the `docker` or `k8s`
#                   runtime, which spawn pi-cloud-agent as its own container.
#   full            slim plus a baked pi-cloud-agent, so the `local` runtime
#                   can run an agent as a child process of the backend.
#
#   docker build -t carrier:slim .
#   docker build -t carrier:full --target full .
#
# `full` trades isolation for not needing a container registry, a Helm chart or
# cluster permissions at run time. The agent then shares the backend's pod,
# filesystem and service-account token, so prefer `docker`/`k8s` wherever the
# agent runs model-authored code.
#
# linux/amd64 only: the script sandbox filters x86_64 system calls and refuses
# to run on anything else.

ARG PI_AGENT_IMAGE=ghcr.io/comtihon/pi-cloud-agent:latest

# ---------------------------------------------------------------------------
# build — the `carrier` program
# ---------------------------------------------------------------------------
# The Rust version here is the one CI tests with: ci.yml reads it from this
# line. The Debian release must not be newer than the runtime stage's, or the
# program asks for a glibc that is not there.
FROM rust:1.100.1-slim-trixie AS build

WORKDIR /src

# Dependencies first, against empty crates, so that this layer is rebuilt only
# when a manifest or the lock file changes. Cargo wants every declared target
# to exist, hence the stub for each [[test]].
COPY --parents Cargo.toml Cargo.lock crates/*/Cargo.toml ./
RUN set -eu; \
    for manifest in crates/*/Cargo.toml; do \
        crate=$(dirname "$manifest"); \
        mkdir -p "$crate/src" "$crate/tests"; \
        touch "$crate/src/lib.rs"; \
        if grep -q '^\[\[bin\]\]' "$manifest"; then echo 'fn main() {}' > "$crate/src/main.rs"; fi; \
        for name in $(awk '/^\[\[test\]\]/ { t = 1; next } t && $1 == "name" { gsub(/"/, "", $3); print $3; t = 0 }' "$manifest"); do \
            echo 'fn main() {}' > "$crate/tests/$name.rs"; \
        done; \
    done; \
    cargo build --release --locked -p carrier-server

# Cargo compares modification times, and a checkout can be older than the stubs.
COPY crates/ crates/
RUN find crates -name '*.rs' -exec touch {} + \
    && cargo build --release --locked -p carrier-server

# ---------------------------------------------------------------------------
# base — everything both images share
# ---------------------------------------------------------------------------
# Python is for `python` steps: the script sandbox and `sandbox: false` run
# `python3` as a child process. uv starts stdio MCP servers (`uvx …`).
FROM python:3.12-slim-trixie AS base

# Update both together: https://get.helm.sh/helm-v<version>-linux-amd64.tar.gz.sha256sum
ARG HELM_VERSION=3.16.4
ARG HELM_SHA256=fc307327959aa38ed8f9f7e66d45492bb022a66c3e5da6063958254b9767d179

# helm for the k8s agent runtime, git and the ssh client for definition
# repositories (docs/definition-repos.md). git older than 2.37 ignores options
# that keep a sync on the checked address, and carrier refuses to use it.
RUN set -eu; \
    apt-get update; \
    apt-get install -y --no-install-recommends curl git openssh-client ca-certificates; \
    dpkg --compare-versions "$(git --version | cut -d' ' -f3)" ge 2.37; \
    pip install --no-cache-dir uv; \
    curl -fsSL -o /tmp/helm.tar.gz "https://get.helm.sh/helm-v${HELM_VERSION}-linux-amd64.tar.gz"; \
    echo "${HELM_SHA256}  /tmp/helm.tar.gz" | sha256sum -c -; \
    tar -xzf /tmp/helm.tar.gz -C /usr/local/bin --strip-components=1 linux-amd64/helm; \
    rm /tmp/helm.tar.gz; \
    apt-get purge -y --auto-remove curl; \
    rm -rf /var/lib/apt/lists/*

# Libraries for `sandbox: false` scripts, as pip requirements separated by
# spaces. Empty: they have the standard library. The default is the Google
# client that scripts written for the Python backend import. Sandboxed scripts
# never see installed packages.
ARG SCRIPT_PACKAGES="google-cloud-storage==2.19.0 google-auth==2.63.7 requests==2.34.2"
RUN if [ -n "${SCRIPT_PACKAGES}" ]; then echo "${SCRIPT_PACKAGES}" | xargs pip install --no-cache-dir; fi

# Relative paths in the configuration start here: workflow files are read from
# /app/graphs (mounted via ConfigMap at run time), and `.env` when there is one.
WORKDIR /app

COPY --from=build /src/target/release/carrier /usr/local/bin/carrier
# Integration workflow packs ship with the image, outside /app/graphs (which a
# ConfigMap may replace); see docs/integration-packs.md.
COPY graphs/integrations/ /opt/carrier/integration-packs/
ENV INTEGRATION_PACKS_PATH=/opt/carrier/integration-packs

# No compiler or build tool ships: an intruder, or a script, has none to use.
RUN set -eu; \
    for tool in rustc cargo rustup cc gcc g++ clang ld as make; do \
        if command -v "$tool"; then echo "the image contains $tool" >&2; exit 1; fi; \
    done; \
    test ! -e /src && test ! -e /usr/local/cargo && test ! -e /usr/local/rustup

# Run as an unprivileged user. The root filesystem can then be mounted
# read-only (helm chart: securityContext.readOnlyRootFilesystem); everything
# the process writes goes to /tmp or $HOME, which the chart mounts as emptyDir:
# uv's cache for stdio MCP servers, helm's config/cache, data source streams.
# Workflow files go to /app/graphs. It is no VOLUME: Kubernetes would give each
# pod an empty one, and edits would be lost without a word.
ENV HOME=/home/carrier \
    UV_CACHE_DIR=/tmp/uv-cache \
    PYTHONDONTWRITEBYTECODE=1
RUN groupadd --gid 10001 carrier \
    && useradd --uid 10001 --gid 10001 --home-dir /home/carrier --create-home --shell /usr/sbin/nologin carrier \
    && install -d -o 10001 -g 10001 /app/graphs
USER 10001:10001

# Fails the build when a shared library is missing.
RUN ["carrier", "--help"]

EXPOSE 8000

# For plain Docker; Kubernetes uses the chart's probes instead.
HEALTHCHECK --interval=30s --timeout=6s --start-period=60s CMD ["carrier", "healthcheck"]

# No ENTRYPOINT, so that `docker run <image> carrier check` works.
CMD ["carrier", "serve"]

# ---------------------------------------------------------------------------
# full — base + pi-cloud-agent, for LOCAL_AGENT_DIR
# ---------------------------------------------------------------------------
# Taken from the published agent image rather than rebuilt here, so the two
# always agree: one image is the single definition of what the agent is.
FROM ${PI_AGENT_IMAGE} AS agent

FROM base AS full

USER root

# node is dynamically linked against libstdc++, which the Python image omits.
# git/ripgrep/jq are what the agent's own tools shell out to.
RUN apt-get update && apt-get install -y --no-install-recommends \
        libstdc++6 git ripgrep jq ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# The Node runtime and the agent itself. /opt/pi carries the baked pi
# extensions that seed-agent-home copies into HOME at start.
COPY --from=agent /usr/local/bin/node /usr/local/bin/node
COPY --from=agent /app /opt/pi-cloud-agent
COPY --from=agent /opt/pi /opt/pi
COPY --from=agent /usr/local/bin/git-credential-env /usr/local/bin/git-credential-env
COPY --from=agent /usr/local/bin/seed-agent-home /usr/local/bin/seed-agent-home

# HOME is where pi writes settings.json / mcp.json / sessions; it must exist
# and be writable by whoever the pod runs as, which is not necessarily uid 1000
# here — this image's main process is the backend, not the agent.
ENV LOCAL_AGENT_DIR=/opt/pi-cloud-agent \
    PI_BAKED_AGENT_DIR=/opt/pi/agent \
    PI_CODING_AGENT_DIR=/tmp/pi/agent \
    npm_config_cache=/tmp/.npm

RUN git config --system credential.helper env \
    && mkdir -p /workspace /tmp/pi/agent \
    && chmod -R a+rX /opt/pi /opt/pi-cloud-agent \
    && chmod 777 /workspace /tmp/pi /tmp/pi/agent

# As in `base`: nothing taken from the agent's image brought one along.
RUN set -eu; \
    for tool in rustc cargo rustup cc gcc g++ clang ld as make; do \
        if command -v "$tool"; then echo "the image contains $tool" >&2; exit 1; fi; \
    done; \
    test ! -e /src && test ! -e /usr/local/cargo && test ! -e /usr/local/rustup

USER 10001:10001

# ---------------------------------------------------------------------------
# slim — the default target, identical to base
# ---------------------------------------------------------------------------
# Last so that a plain `docker build .` still produces the backend-only image.
FROM base AS slim
