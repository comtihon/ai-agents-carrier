//! Which requests of a trusted client go through the deployment's proxy.
//!
//! The metadata server and services of the cluster hand out credentials for
//! asking, and the token is in the clear on plain HTTP. A proxy must never see
//! these requests, whatever `NO_PROXY` says.

use std::net::IpAddr;

use carrier_core::{Error, Result};
use url::{Host, Url};

use crate::egress::{host_matches, is_metadata_name, is_public};

/// Suffixes of names that only mean something inside a network.
const INTERNAL_SUFFIXES: [&str; 5] = ["localhost", "local", "internal", "svc", "home.arpa"];

/// Variables naming a host that is contacted directly.
const INTERNAL_HOST_VARIABLES: [&str; 2] = ["KUBERNETES_SERVICE_HOST", "GCE_METADATA_HOST"];

/// The proxies of this deployment.
#[derive(Clone, Default)]
pub(crate) struct ProxyRules {
    http: Option<Url>,
    https: Option<Url>,
    /// Names contacted directly, with their subdomains.
    direct_names: Vec<String>,
    direct_networks: Vec<(IpAddr, u8)>,
    /// `NO_PROXY=*`.
    all_direct: bool,
}

impl ProxyRules {
    /// From `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY`; the lower
    /// case names win.
    pub fn from_lookup(var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let set = |name: &str| var(name).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        let either = |name: &str| set(&name.to_lowercase()).or_else(|| set(name));
        let proxy = |name: &str| either(name).map(|value| parse_proxy(name, &value)).transpose();
        let all = proxy("ALL_PROXY")?;
        let mut rules = Self {
            http: proxy("HTTP_PROXY")?.or_else(|| all.clone()),
            https: proxy("HTTPS_PROXY")?.or(all),
            ..Self::default()
        };
        let internal = INTERNAL_HOST_VARIABLES.iter().filter_map(|name| set(name));
        let exceptions = either("NO_PROXY").unwrap_or_default();
        for entry in internal.chain(exceptions.split(',').map(|e| e.trim().to_owned())) {
            rules.add_direct(&entry);
        }
        Ok(rules)
    }

    /// `*`, a name, an address or a network. A port is ignored: the whole host
    /// is contacted directly.
    fn add_direct(&mut self, entry: &str) {
        let (address, prefix) = entry.split_once('/').map_or((entry, None), |(a, p)| (a, p.parse().ok()));
        let without_port = match address.rsplit_once(':') {
            Some((host, port)) if port.parse::<u16>().is_ok() && (!host.contains(':') || host.ends_with(']')) => host,
            _ => address,
        };
        let host = without_port.trim_start_matches('[').trim_end_matches(']');
        if host == "*" {
            self.all_direct = true;
        } else if let Ok(ip) = host.parse::<IpAddr>() {
            self.direct_networks.push((ip, prefix.unwrap_or(u8::MAX)));
        } else if !host.is_empty() {
            self.direct_names.push(host.to_owned());
        }
    }

    pub fn is_empty(&self) -> bool {
        self.http.is_none() && self.https.is_none()
    }

    /// The proxy for a request to `target`. `None`: contact it directly.
    pub fn proxy_for(&self, target: &Url) -> Option<Url> {
        let direct = self.all_direct
            || match target.host()? {
                Host::Ipv4(ip) => self.is_direct_address(ip.into()),
                Host::Ipv6(ip) => self.is_direct_address(ip.into()),
                Host::Domain(name) => self.is_direct_name(name),
            };
        if direct {
            return None;
        }
        match target.scheme() {
            "http" => self.http.clone(),
            "https" => self.https.clone(),
            _ => None,
        }
    }

    fn is_direct_address(&self, ip: IpAddr) -> bool {
        !is_public(ip) || self.direct_networks.iter().any(|(network, prefix)| contains(*network, *prefix, ip))
    }

    fn is_direct_name(&self, name: &str) -> bool {
        let name = name.trim_end_matches('.');
        // A name without a dot is completed by the resolver's search list,
        // which a proxy does not have.
        !name.contains('.')
            || is_metadata_name(name)
            || host_matches(name, &INTERNAL_SUFFIXES)
            || host_matches(name, &self.direct_names)
    }
}

/// Errors do not quote the value: it may hold a password.
fn parse_proxy(name: &str, value: &str) -> Result<Url> {
    let url = if value.contains("://") { Url::parse(value) } else { Url::parse(&format!("http://{value}")) };
    url.ok().filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host()).ok_or_else(|| {
        Error::Invalid(format!("{name} is not usable as a proxy; expected http://host:port or https://host:port"))
    })
}

fn contains(network: IpAddr, prefix: u8, ip: IpAddr) -> bool {
    let (network, ip, bits) = match (network, ip) {
        (IpAddr::V4(n), IpAddr::V4(i)) => (u128::from(u32::from(n)), u128::from(u32::from(i)), 32),
        (IpAddr::V6(n), IpAddr::V6(i)) => (u128::from(n), u128::from(i), 128),
        _ => return false,
    };
    let host_bits = u32::from(128 - prefix.min(bits)) - u32::from(128 - bits);
    (network ^ ip).checked_shr(host_bits).unwrap_or(0) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(vars: &[(&str, &str)]) -> Result<ProxyRules> {
        ProxyRules::from_lookup(|name| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_owned()))
    }

    fn proxy(rules: &ProxyRules, target: &str) -> Option<String> {
        rules.proxy_for(&Url::parse(target).unwrap()).map(String::from)
    }

    #[test]
    fn internal_targets_are_always_direct() {
        let rules = rules(&[
            ("ALL_PROXY", "http://proxy.corp:3128"),
            ("KUBERNETES_SERVICE_HOST", "34.118.224.1"),
            ("GCE_METADATA_HOST", "metadata.emulator.example:8080"),
        ])
        .unwrap();
        for direct in [
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata.google.internal./",
            "http://METADATA/",
            "http://metadata.goog/",
            "http://169.254.169.254/",
            "http://[fd00:ec2::254]/",
            "http://metadata.emulator.example:8080/",
            "https://34.118.224.1:443/api",
            "https://kubernetes.default.svc/api",
            "http://agent.ns.svc.cluster.local:8000/",
            "http://10.4.0.7:8000/",
            "http://[::1]/",
            "http://[::ffff:10.0.0.1]/",
            "http://localhost:9000/",
            "http://host.docker.internal/",
            "http://minio:9000/",
        ] {
            assert_eq!(proxy(&rules, direct), None, "{direct}");
        }
        for proxied in ["https://oauth2.googleapis.com/token", "http://1.1.1.1/", "https://notlocal.example/"] {
            assert_eq!(proxy(&rules, proxied).as_deref(), Some("http://proxy.corp:3128/"), "{proxied}");
        }
    }

    #[test]
    fn reads_the_usual_variables() {
        let by_scheme = rules(&[("HTTP_PROXY", "plain:1"), ("https_proxy", "https://u:p@tls:2"), ("ALL_PROXY", "x:3")]);
        let by_scheme = by_scheme.unwrap();
        assert_eq!(proxy(&by_scheme, "http://a.example/").as_deref(), Some("http://plain:1/"));
        assert_eq!(proxy(&by_scheme, "https://a.example/").as_deref(), Some("https://u:p@tls:2/"));
        let lower = rules(&[("HTTP_PROXY", "upper:1"), ("http_proxy", "lower:1")]).unwrap();
        assert_eq!(proxy(&lower, "http://a.example/").as_deref(), Some("http://lower:1/"));
        assert_eq!(proxy(&lower, "https://a.example/"), None);
        assert!(rules(&[("NO_PROXY", "a"), ("HTTP_PROXY", " ")]).unwrap().is_empty());
    }

    #[test]
    fn exceptions_are_names_addresses_and_networks() {
        let with = |no: &str| rules(&[("ALL_PROXY", "p:1"), ("NO_PROXY", no)]).unwrap();
        let some =
            with("corp.example, .dotted.example,8.8.0.0/16, 1.1.1.1,2600:1::/32,port.example:8443,[2600:2::1]:80");
        for (target, direct) in [
            ("https://corp.example/", true),
            ("https://idp.corp.example/", true),
            ("https://notcorp.example/", false),
            ("https://a.dotted.example/", true),
            ("https://port.example/", true),
            ("http://8.8.4.4/", true),
            ("http://8.9.4.4/", false),
            ("http://1.1.1.1/", true),
            ("http://1.1.1.2/", false),
            ("http://[2600:1:5::1]/", true),
            ("http://[2600:2::1]/", true),
            ("http://[2600:2::2]/", false),
        ] {
            assert_eq!(proxy(&some, target).is_none(), direct, "{target}");
        }
        assert_eq!(proxy(&with("*"), "https://a.example/"), None);
        assert_eq!(proxy(&with("0.0.0.0/0"), "http://9.9.9.9/"), None);
    }

    #[test]
    fn an_unusable_proxy_is_named_without_its_password() {
        for bad in ["socks5://u:hunter2@p:1", "http://u:hunter2@", "http://u:hunter2@p:port"] {
            let error = rules(&[("HTTPS_PROXY", bad)]).err().unwrap().to_string();
            assert!(error.contains("HTTPS_PROXY") && !error.contains("hunter2"), "{error}");
        }
    }
}
