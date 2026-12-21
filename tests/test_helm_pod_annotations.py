"""The backend pod must not be deleted by the cluster autoscaler.

Carrier runs a single replica that holds live agent sessions; a scale-down
move cancels every agent working at that moment. The chart therefore ships
``safe-to-evict: "false"`` by default and renders ``podAnnotations`` on the pod.
"""
from __future__ import annotations

from pathlib import Path

import yaml

HELM = Path(__file__).resolve().parents[1] / "helm"


def test_backend_pod_is_not_evictable_by_the_autoscaler_by_default():
    values = yaml.safe_load((HELM / "values.yaml").read_text())
    assert values["podAnnotations"]["cluster-autoscaler.kubernetes.io/safe-to-evict"] == "false"


def test_deployment_renders_the_pod_annotations():
    template = (HELM / "templates" / "deployment.yaml").read_text()
    pod_meta = template.split("  template:", 1)[1].split("    spec:", 1)[0]
    assert ".Values.podAnnotations" in pod_meta
