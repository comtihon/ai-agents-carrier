use std::sync::LazyLock;

use carrier_core::ports::glob_match;
use carrier_core::{Object, Value};
use regex::Regex;

use crate::text::pattern;

/// What an agent definition may make Helm deploy. Whoever may edit an agent
/// must not thereby get any chart with any pod spec: another identity, secrets,
/// host paths, a chosen node.
#[derive(Debug, Clone, Default)]
pub struct HelmPolicy {
    /// `AGENT_HELM_CHART_ALLOWLIST`, globs. Empty: any chart.
    pub charts: Vec<String>,
    /// `AGENT_HELM_REGISTRY_LOGIN_ALLOWLIST`, globs of `<host>/<path>`: where
    /// carrier's own access token may be sent. Empty: nowhere.
    pub registry_logins: Vec<String>,
}

/// Identity, mounts, environment, privileges and placement: a value is dropped
/// when any segment of its key is one of these.
static FORBIDDEN: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^(serviceaccount|serviceaccountname|automountserviceaccounttoken|volumes?|volumemounts?|extravolumes?|extravolumemounts?|env|envfrom|extraenv|extraenvfrom|hostpath|hostnetwork|hostpid|hostipc|securitycontext|podsecuritycontext|containersecuritycontext|privileged|nodename|nodeselector|tolerations|affinity|initcontainers|sidecars|extracontainers)(\[.*\])?$",
    )
});

impl HelmPolicy {
    pub fn allows_chart(&self, chart: &str) -> bool {
        self.charts.is_empty() || self.charts.iter().any(|glob| glob_match(glob, chart))
    }

    /// The registry to log in to for `chart`. Host and path are matched
    /// separately, so a `*` for the host cannot swallow a `/`.
    pub fn login_host<'a>(&self, chart: &'a str) -> Option<&'a str> {
        let reference = chart.strip_prefix("oci://")?;
        let (host, path) = reference.split_once('/').unwrap_or((reference, ""));
        if host.is_empty() || host.contains('@') {
            return None;
        }
        let allowed = self.registry_logins.iter().any(|glob| {
            let (host_glob, path_glob) = glob.split_once('/').unwrap_or((glob, "*"));
            let path_glob = if path_glob.is_empty() { "*" } else { path_glob };
            glob_match(host_glob, host) && glob_match(path_glob, path)
        });
        allowed.then_some(host)
    }

    /// `key=value` of what an agent may set, and the keys that were dropped.
    pub(super) fn values(values: &Object) -> (Vec<String>, Vec<&str>) {
        let (mut kept, mut dropped) = (Vec::new(), Vec::new());
        for (key, value) in values {
            if key.split('.').any(|segment| FORBIDDEN.is_match(segment)) {
                dropped.push(key.as_str());
                continue;
            }
            match value {
                // `--set` has no form for them.
                Value::Object(_) => {}
                Value::String(text) => kept.push(format!("{key}={text}")),
                other => kept.push(format!("{key}={other}")),
            }
        }
        (kept, dropped)
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    #[test]
    fn values_that_shape_the_pods_rights_are_dropped() {
        let values = json!({
            "image.tag": "v1", "replicas": 2, "debug": true, "nested": { "a": 1 },
            "serviceAccount.name": "admin", "env.TOKEN": "x", "pod.securityContext.privileged": true,
            "volumes[0].hostPath.path": "/", "NodeSelector.zone": "a", "environment": "prod",
        });
        let (kept, dropped) = HelmPolicy::values(values.as_object().unwrap());
        assert_eq!(kept, ["image.tag=v1", "replicas=2", "debug=true", "environment=prod"]);
        assert_eq!(
            dropped,
            [
                "serviceAccount.name",
                "env.TOKEN",
                "pod.securityContext.privileged",
                "volumes[0].hostPath.path",
                "NodeSelector.zone"
            ]
        );
    }

    #[test]
    fn charts_and_registries() {
        let policy = HelmPolicy {
            charts: vec!["oci://eu-docker.pkg.dev/acme/*".into()],
            registry_logins: vec!["*-docker.pkg.dev/acme/*".into(), "ghcr.io".into()],
        };
        assert!(policy.allows_chart("oci://eu-docker.pkg.dev/acme/charts/agent"));
        assert!(!policy.allows_chart("oci://evil.example/agent"));
        assert!(HelmPolicy::default().allows_chart("./any"));
        for (chart, host) in [
            ("oci://eu-docker.pkg.dev/acme/charts/agent", Some("eu-docker.pkg.dev")),
            ("oci://ghcr.io/x/y", Some("ghcr.io")),
            ("oci://eu-docker.pkg.dev/other/agent", None),
            ("oci://evil.example/x-docker.pkg.dev/acme/agent", None),
            ("oci://u:p@ghcr.io/x", None),
            ("https://ghcr.io/x", None),
        ] {
            assert_eq!(policy.login_host(chart), host, "{chart}");
        }
        assert_eq!(HelmPolicy::default().login_host("oci://ghcr.io/x"), None);
    }
}
