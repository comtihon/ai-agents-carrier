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

/// A path `--set` reads as it is written here: `a.b[0]`, `a.with\.dot/b`.
/// Anything else could spell a forbidden name in a way the filter misses, or
/// set a second value.
static KEY: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(?:[A-Za-z0-9_/-]|\\\.)+(?:\[\d+\])*(?:\.(?:[A-Za-z0-9_/-]|\\\.)+(?:\[\d+\])*)*$"));

impl HelmPolicy {
    pub fn allows_chart(&self, chart: &str) -> bool {
        self.charts.is_empty() || (!climbs(chart) && self.charts.iter().any(|glob| glob_match(glob, chart)))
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

    /// Arguments for what an agent may set, and the keys that were dropped.
    pub(super) fn values(values: &Object) -> (Vec<[String; 2]>, Vec<&str>) {
        let (mut kept, mut dropped) = (Vec::new(), Vec::new());
        for (key, value) in values {
            let allowed = KEY.is_match(key) && !key.split('.').any(|segment| FORBIDDEN.is_match(segment));
            match argument(key, value).filter(|_| allowed) {
                Some(argument) => kept.push(argument),
                None => dropped.push(key.as_str()),
            }
        }
        (kept, dropped)
    }
}

/// `text` in a `--set` expression. Unescaped, a comma in a value would set
/// further values of the chart.
pub(super) fn literal(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | ',' | '.' | '=' | '[' | ']' | '{' | '}') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// `None`: a map, for which the flags have no form; inside a list it could
/// have any key.
fn argument(key: &str, value: &Value) -> Option<[String; 2]> {
    let set = |value: String| Some(["--set".to_owned(), format!("{key}={value}")]);
    match value {
        Value::Object(_) => None,
        Value::Array(items) if items.iter().any(|item| item.is_object() || item.is_array()) => None,
        Value::Array(_) => Some(["--set-json".to_owned(), format!("{key}={value}")]),
        Value::String(text) if is_list(text) => set(text.clone()),
        Value::String(text) => set(literal(text)),
        other => set(other.to_string()),
    }
}

/// `{a,b}` is how `--set` writes a list. It ends at the first `}`: what
/// follows could set something else.
fn is_list(text: &str) -> bool {
    let items = text.strip_prefix('{').and_then(|rest| rest.strip_suffix('}'));
    items.is_some_and(|items| !items.contains(['{', '}', '\\']))
}

/// Whether a part of `chart` leads out of the directory before it.
fn climbs(chart: &str) -> bool {
    chart.split(['/', '\\']).any(|part| part.to_ascii_lowercase().replace("%2e", ".") == "..")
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
        let kept: Vec<String> = kept.iter().map(|argument| argument.join(" ")).collect();
        assert_eq!(
            kept,
            ["--set image.tag=v1", "--set replicas=2", "--set debug=true", "--set environment=prod"]
        );
        assert_eq!(
            dropped,
            [
                "nested",
                "serviceAccount.name",
                "env.TOKEN",
                "pod.securityContext.privileged",
                "volumes[0].hostPath.path",
                "NodeSelector.zone"
            ]
        );
    }

    #[test]
    fn a_value_sets_only_its_own_key() {
        for (value, expected) in [
            (json!("v1,serviceAccount.name=admin"), Some(r"--set k=v1\,serviceAccount\.name\=admin")),
            (json!("a\\"), Some(r"--set k=a\\")),
            (json!("{a,b=c}"), Some("--set k={a,b=c}")),
            (json!("{a},hostPath.path=/"), Some(r"--set k=\{a\}\,hostPath\.path\=/")),
            (json!("{a},x={b}"), Some(r"--set k=\{a\}\,x\=\{b\}")),
            (json!(["a,env.X=1", 2]), Some(r#"--set-json k=["a,env.X=1",2]"#)),
            (json!([{ "hostPath": { "path": "/" } }]), None),
            (json!([["a"]]), None),
            (json!(null), Some("--set k=null")),
        ] {
            let values = Object::from_iter([("k".to_owned(), value)]);
            let (kept, _) = HelmPolicy::values(&values);
            assert_eq!(kept.first().map(|argument| argument.join(" ")).as_deref(), expected);
        }
        for (key, kept) in [
            (r"podAnnotations.iam\.gke\.io/account", true),
            ("args[0]", true),
            // Helm drops the backslash.
            (r"service\Account.name", false),
            ("image.tag=1,serviceAccount.name", false),
            ("image.tag,volumes[0].name", false),
            ("tag={a},env.X", false),
            ("", false),
            (" serviceAccount.name", false),
        ] {
            let values = Object::from_iter([(key.to_owned(), json!("x"))]);
            assert_eq!(!HelmPolicy::values(&values).0.is_empty(), kept, "{key}");
        }
    }

    #[test]
    fn a_listed_directory_cannot_be_left() {
        let policy = HelmPolicy { charts: vec!["./charts/*".into(), "https://ok/*".into()], ..HelmPolicy::default() };
        assert!(policy.allows_chart("./charts/agent..v2"));
        for chart in ["./charts/../../tmp/x", r"./charts/..\x", "https://ok/%2e%2E/x", "./charts/.."] {
            assert!(!policy.allows_chart(chart), "{chart}");
        }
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
