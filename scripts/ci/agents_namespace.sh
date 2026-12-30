#!/usr/bin/env bash
# agents_namespace.sh <agents' namespace> <release namespace> <backend's service and ServiceAccount>
#
# What the namespace of k8s agents (helm/templates/agents.yaml) must refuse.
# Runs as the cluster's admin, so a refusal comes from the policies.
set -euo pipefail

agents=$1
release=$2
backend=$3
failed=0

report() { echo "$1 $2"; if [ "$1" = FAILED ]; then failed=1; fi; }

# pod <name> <python code> [<further fields of the spec, as JSON>]: a pod like an agent's
pod() {
    python3 - "$@" <<'PY'
import json, sys
name, code, *extra = sys.argv[1:]
spec = {
    "serviceAccountName": "carrier-agent",
    "restartPolicy": "Never",
    "securityContext": {"runAsNonRoot": True, "runAsUser": 1000, "seccompProfile": {"type": "RuntimeDefault"}},
}
container = {
    "name": "agent", "image": "python:3.12-slim", "command": ["python", "-c", code],
    "securityContext": {"allowPrivilegeEscalation": False, "capabilities": {"drop": ["ALL"]}},
}
changes = json.loads(extra[0]) if extra else {}
container.update(changes.pop("container", {}))
spec.update(changes, containers=[container])
print(json.dumps({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": name}, "spec": spec}))
PY
}

# refused <what> <part of the reason>, the object on stdin
refused() {
    local answer
    if answer=$(kubectl create -n "$agents" --dry-run=server -f - 2>&1); then
        report FAILED "accepted: $1"
    elif [[ $answer == *"$2"* ]]; then
        report ok "refused: $1"
    else
        report FAILED "refused for another reason: $1: $answer"
    fi
}

if pod plain pass | kubectl create -n "$agents" --dry-run=server -f - >/dev/null; then
    report ok "accepted: a plain agent pod"
else
    report FAILED "refused: a plain agent pod"
fi
pod x pass '{"volumes": [{"name": "s", "secret": {"secretName": "x"}}]}' | refused "a Secret as a volume" "agent pods may only use"
pod x pass '{"container": {"env": [{"name": "A", "valueFrom": {"secretKeyRef": {"name": "x", "key": "x"}}}]}}' |
    refused "a Secret in a variable" "may not read Secrets"
pod x pass '{"container": {"envFrom": [{"secretRef": {"name": "x"}}]}}' | refused "a Secret as the environment" "may not read Secrets"
pod x pass '{"serviceAccountName": "default", "automountServiceAccountToken": false}' | refused "another ServiceAccount" "carrier-agent ServiceAccount"
pod x pass '{"automountServiceAccountToken": true}' | refused "an API server token" "agent pods may only use"
pod x pass '{"container": {"image": "python-evil:1"}}' | refused "another image" "agents.allowedImages"
pod x pass '{"hostNetwork": true}' | refused "the host's network" "restricted"
pod x pass '{"securityContext": {}}' | refused "root" "restricted"
printf '{"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "x", "annotations": {"kubernetes.io/service-account.name": "carrier-agent"}}, "type": "kubernetes.io/service-account-token"}' |
    refused "a ServiceAccount token Secret" "only Helm release records"
printf '{"apiVersion": "v1", "kind": "Service", "metadata": {"name": "x"}, "spec": {"type": "NodePort", "ports": [{"port": 1}]}}' |
    refused "a Service open to the outside" "must be ClusterIP"

# may <yes|no> <verb> <resource> <namespace>: the backend's own permissions
may() {
    local answer
    answer=$(kubectl auth can-i "$2" "$3" -n "$4" --as="system:serviceaccount:$release:$backend" 2>/dev/null || true)
    if [ "$answer" = "$1" ]; then report ok "backend, $2 $3 in $4: $1"; else report FAILED "backend, $2 $3 in $4: '$answer' instead of $1"; fi
}
may yes create deployments.apps "$agents"
may no create pods "$agents"
may no create pods/exec "$agents"
may no create serviceaccounts "$agents"
may no create serviceaccounts/token "$agents"
may no create rolebindings.rbac.authorization.k8s.io "$agents"
may no delete networkpolicies.networking.k8s.io "$agents"
may no get secrets "$release"
may no create deployments.apps "$release"

# The network, seen from a running agent pod. The first address shows that the
# others are blocked rather than the pod being offline.
database=$(kubectl get service mongo -n "$release" -o jsonpath='{.spec.clusterIP}')
code="
import socket, sys, time
def reaches(host, port):
    try:
        socket.create_connection((host, port), 5).close()
        return True
    except OSError:
        return False
begun = time.monotonic()
for _ in range(10):
    if reaches('$backend.$release.svc.cluster.local', 8000):
        break
    time.sleep(1)
else:
    sys.exit('the backend is out of reach')
# Network plugins may apply policies to a new pod with a delay.
while True:
    wrong = [host for host, port in (('$database', 27017), ('kubernetes.default.svc.cluster.local', 443)) if reaches(host, port)]
    after = time.monotonic() - begun
    print(f'{after:.1f}s: reached {wrong}', flush=True)
    if not wrong or after > 40:
        break
    time.sleep(1)
if not reaches('$backend.$release.svc.cluster.local', 8000):
    sys.exit('the backend is out of reach once the policies apply')
sys.exit(1 if wrong else 0)
"
pod network "$code" | kubectl create -n "$agents" -f - >/dev/null
phase=
for _ in $(seq 90); do
    phase=$(kubectl get pod network -n "$agents" -o jsonpath='{.status.phase}')
    case $phase in Succeeded | Failed) break ;; esac
    sleep 2
done
kubectl logs network -n "$agents" | sed -n '1p;$p'
if [ "$phase" = Succeeded ]; then
    report ok "an agent reaches the backend, but neither its database nor the API server"
else
    report FAILED "network of an agent: $phase $(kubectl logs network -n "$agents" 2>&1 | tail -3)"
fi
if [ "$phase" != Succeeded ]; then
    kubectl get networkpolicy -n "$agents" -o yaml
    kubectl logs -n kube-system -l app=kindnet --tail 40 || true
fi
kubectl delete pod network -n "$agents" --wait=false >/dev/null

exit "$failed"
