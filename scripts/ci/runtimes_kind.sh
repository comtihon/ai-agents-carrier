#!/usr/bin/env bash
# runtimes_kind.sh <carrier image> <kind cluster>
#
# Installs the chart into the cluster kubectl points at, once per place pods can
# run in: the release's namespace for scripts and agents, then a namespace of
# their own for each, with admission policies, quota and network policy.
set -euo pipefail

image=$1
cluster=$2
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
namespace=carrier-ci
service=carrier-ai-agents-carrier
forward=

finish() {
    status=$?
    if [ -n "$forward" ]; then kill "$forward" 2>/dev/null || true; fi
    if [ "$status" -ne 0 ]; then
        kubectl get pods,events -A || true
        kubectl logs -n "$namespace" "deployment/$service" --tail 200 || true
    fi
    exit "$status"
}
trap finish EXIT

# The agent's chart has to be somewhere carrier can read it.
cp -R "$here/agent-chart" "$here/fake_agent.py" "$work/"
mv "$work/fake_agent.py" "$work/agent-chart/"
printf 'FROM %s\nCOPY agent-chart /opt/ci/agent-chart\n' "$image" > "$work/Dockerfile"
docker build -t carrier-with-agent-chart:ci "$work"
kind load docker-image carrier-with-agent-chart:ci --name "$cluster"

kubectl create namespace "$namespace"
kubectl create deployment mongo -n "$namespace" --image=mongo:7
kubectl expose deployment mongo -n "$namespace" --port=27017
kubectl rollout status deployment/mongo -n "$namespace" --timeout=180s

cat > "$work/values.yaml" <<EOF
image: {repository: carrier-with-agent-chart, tag: ci, pullPolicy: Never}
config:
  WORKFLOW_BACKEND: mongodb
  MONGODB_URI: mongodb://mongo:27017
  MONGODB_DATABASE: ci
  AGENT_CALLBACK_URL: http://$service.$namespace.svc.cluster.local:8000
  AGENT_HELM_CHART_ALLOWLIST: '["/opt/ci/agent-chart"]'
  EGRESS_ALLOWED_INTERNAL_HOSTS: '["127.0.0.1"]'
EOF

# install_and_run <helm arguments> -- <runtime_smoke.py arguments>
install_and_run() {
    local options=()
    while [ "$1" != -- ]; do options+=("$1"); shift; done
    shift
    helm upgrade --install carrier "$here/../../helm" -n "$namespace" -f "$work/values.yaml" "${options[@]}"
    kubectl rollout status "deployment/$service" -n "$namespace" --timeout=300s
    kubectl port-forward -n "$namespace" "service/$service" 18000:8000 >/dev/null &
    forward=$!
    for _ in $(seq 30); do curl -sf http://127.0.0.1:18000/health >/dev/null && break; sleep 1; done
    python3 "$here/runtime_smoke.py" --url http://127.0.0.1:18000 --own-url http://127.0.0.1:8000 "$@"
    kill "$forward"
    wait "$forward" 2>/dev/null || true
    forward=
}

install_and_run --set config.AGENT_NAMESPACE="$namespace" -- \
    --scripts local,k8s --agent k8s --agent-chart /opt/ci/agent-chart
install_and_run --set sandbox.namespace=carrier-ci-sandbox --set agents.namespace=carrier-ci-agents \
    --set 'agents.allowedImages={python}' -- \
    --scripts k8s --agent k8s --agent-chart /opt/ci/agent-chart
bash "$here/agents_namespace.sh" carrier-ci-agents "$namespace" "$service"
