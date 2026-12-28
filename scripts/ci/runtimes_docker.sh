#!/usr/bin/env bash
# runtimes_docker.sh <carrier image>
#
# Runs the image next to the Docker daemon it uses: scripts in the local
# sandbox and in containers, and one agent as a container.
set -euo pipefail

image=$1
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
# Carrier hands script input to containers as a bind mount, so its temporary
# directory has the same path inside and outside.
shared=/tmp/carrier-ci
url=http://127.0.0.1:8000

finish() {
    status=$?
    if [ "$status" -ne 0 ]; then docker logs --tail 200 carrier-ci || true; fi
    docker rm -f carrier-ci carrier-ci-mongo carrier-ci-registry >/dev/null 2>&1 || true
    exit "$status"
}
trap finish EXIT

# What `sandbox: false` scripts may import (SCRIPT_PACKAGES in the Dockerfile).
docker run --rm "$image" python3 -c '
import google.auth.transport.requests
from google.auth import impersonated_credentials
from google.cloud import storage'

docker run -d --name carrier-ci-mongo -p 127.0.0.1:27018:27017 mongo:7
# The docker runtime always pulls, so the agent needs a registry.
docker run -d --name carrier-ci-registry -p 127.0.0.1:5000:5000 registry:2
cp "$here/fake_agent.py" "$work/"
cat > "$work/Dockerfile" <<'EOF'
FROM python:3.12-slim
COPY fake_agent.py /
CMD ["python", "/fake_agent.py"]
EOF
docker build -t localhost:5000/fake-agent "$work"
for _ in $(seq 30); do curl -sf http://localhost:5000/v2/ >/dev/null && break; sleep 1; done
docker push localhost:5000/fake-agent
docker pull python:3.12-slim # the image of sandbox containers; carrier does not pull it

sudo install -d -o 10001 -g 10001 -m 755 "$shared"
docker run -d --name carrier-ci --network host \
    --group-add "$(stat -c %g /var/run/docker.sock)" \
    -v /var/run/docker.sock:/var/run/docker.sock -v "$shared:$shared" -e TMPDIR="$shared" \
    -e WORKFLOW_BACKEND=mongodb -e MONGODB_URI=mongodb://127.0.0.1:27018 -e MONGODB_DATABASE=ci \
    -e BASE_URL="$url" -e EGRESS_ALLOWED_INTERNAL_HOSTS=127.0.0.1 \
    "$image"
for _ in $(seq 60); do curl -sf "$url/health" >/dev/null && break; sleep 1; done
docker exec carrier-ci carrier healthcheck

python3 "$here/runtime_smoke.py" --url "$url" --own-url "$url" \
    --scripts local,docker --agent docker --agent-image localhost:5000/fake-agent

# A stopped container has handed its runs over; 137 would mean it was killed.
docker stop -t 90 carrier-ci >/dev/null
code=$(docker inspect -f '{{.State.ExitCode}}' carrier-ci)
[ "$code" = 0 ] || { echo "::error::carrier ended with $code on SIGTERM"; exit 1; }
