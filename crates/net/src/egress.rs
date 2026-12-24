//! Which addresses a request may go to.
//!
//! A data source pointed at the cloud metadata server can read carrier's own
//! service-account token, and a Kubernetes NetworkPolicy does not stop it: the
//! node answers before the policy applies. So the check is made in-process, on
//! every connection whose target comes from a definition.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use carrier_core::{Error, Result};
use url::{Host, Url};

/// Which internal hosts may be reached; everything private is refused by default.
#[derive(Debug, Clone, Default)]
pub struct EgressPolicy {
    /// `EGRESS_ALLOWED_INTERNAL_HOSTS`. Subdomains match. Link-local and
    /// metadata targets stay blocked even for these.
    pub allowed_internal_hosts: Vec<String>,
}

const METADATA_HOSTS: [&str; 5] =
    ["metadata", "metadata.google.internal", "metadata.goog", "instance-data", "instance-data.ec2.internal"];

/// The AWS metadata server over IPv6. Unique-local, so an allow-listed name
/// could otherwise reach it.
const AWS_METADATA_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254);

fn normalize(host: &str) -> String {
    host.trim().trim_end_matches('.').trim_start_matches('[').trim_end_matches(']').to_lowercase()
}

/// Whether `name` is one a cloud gives its metadata server.
pub(crate) fn is_metadata_name(name: &str) -> bool {
    let name = normalize(name);
    METADATA_HOSTS.contains(&name.as_str()) || (name.starts_with("metadata.") && name.ends_with(".internal"))
}

/// Whether `host` equals a pattern or is a subdomain of it. A leading `.` or
/// `*.` in a pattern is accepted and ignored.
pub fn host_matches<S: AsRef<str>>(host: &str, patterns: &[S]) -> bool {
    let host = normalize(host);
    patterns.iter().any(|raw| {
        let pattern = normalize(raw.as_ref());
        let pattern = pattern.trim_start_matches('*').trim_start_matches('.');
        !pattern.is_empty() && host.strip_suffix(pattern).is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
}

/// The IPv4 address an IPv6 one stands for: mapped, 6to4 or NAT64.
fn unwrap_v4(ip: IpAddr) -> IpAddr {
    let IpAddr::V6(v6) = ip else { return ip };
    if let Some(v4) = v6.to_ipv4_mapped() {
        return IpAddr::V4(v4);
    }
    let s = v6.segments();
    let join = |hi: u16, lo: u16| IpAddr::V4(Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)));
    match s {
        [0x2002, hi, lo, ..] => join(hi, lo),
        [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => join(hi, lo),
        _ => ip,
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || a == 0
        || a >= 224 // multicast, reserved, broadcast
        || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 198 && (b == 18 || b == 19))) // benchmarking
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let global_unicast = s[0] & 0xe000 == 0x2000;
    let special = (s[0] == 0x2001 && s[1] < 0x200) // Teredo, ORCHID, …
        || (s[0] == 0x2001 && s[1] == 0xdb8)
        || (s[0] == 0x3fff && s[1] < 0x1000);
    global_unicast && !special
}

/// Whether `ip` is an address on the public internet.
pub fn is_public(ip: IpAddr) -> bool {
    match unwrap_v4(ip) {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.segments()[0] & 0xffc0 == 0xfe80 || v6 == AWS_METADATA_V6,
    }
}

impl EgressPolicy {
    /// Refuse `ip`, which `host` resolved to, unless it may be contacted.
    pub fn check_ip(&self, ip: IpAddr, host: &str) -> Result<()> {
        if is_link_local(unwrap_v4(ip)) {
            return Err(Error::Forbidden(format!(
                "{host} resolves to link-local address {ip}; the metadata server and other link-local targets are \
                 never reachable from workflows"
            )));
        }
        if is_public(ip) || host_matches(host, &self.allowed_internal_hosts) {
            return Ok(());
        }
        Err(Error::Forbidden(format!(
            "{host} resolves to non-public address {ip}; add the host to EGRESS_ALLOWED_INTERNAL_HOSTS if it is a \
             trusted internal service"
        )))
    }

    /// Every address of one DNS answer must pass: a mixed answer is a
    /// rebinding attempt.
    pub(crate) fn check_all(&self, ips: &[IpAddr], host: &str) -> Result<()> {
        ips.iter().try_for_each(|ip| self.check_ip(*ip, host))
    }

    /// Everything about a URL that can be judged without DNS: scheme, metadata
    /// names, literal addresses.
    pub fn check_url_text(&self, url: &Url) -> Result<()> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Error::Forbidden(format!("URL scheme '{}' is not allowed", url.scheme())));
        }
        match url.host() {
            None => Err(Error::Forbidden("request URL has no host".into())),
            Some(Host::Ipv4(ip)) => self.check_ip(ip.into(), &ip.to_string()),
            Some(Host::Ipv6(ip)) => self.check_ip(ip.into(), &ip.to_string()),
            Some(Host::Domain(name)) => {
                let name = normalize(name);
                if name.is_empty() {
                    return Err(Error::Forbidden("request URL has no host".into()));
                }
                if is_metadata_name(&name) {
                    return Err(Error::Forbidden(format!("requests to the metadata server ({name}) are not allowed")));
                }
                Ok(())
            }
        }
    }
}

/// Google tokens carrier minted go to Google APIs only.
pub fn check_google_target(url: &str) -> Result<()> {
    let host = crate::binding::url_host(url);
    if host_matches(&host, &["googleapis.com"]) {
        return Ok(());
    }
    Err(Error::Forbidden(format!("Google credentials are only sent to *.googleapis.com, not {host}")))
}

/// Carrier's own service identity token goes to `SERVICE_IDENTITY_ALLOWED_HOSTS` only.
pub fn check_service_identity_target(url: &str, allowed_hosts: &[String]) -> Result<()> {
    let host = crate::binding::url_host(url);
    if host_matches(&host, allowed_hosts) {
        return Ok(());
    }
    let configured = if allowed_hosts.is_empty() { "none configured".to_owned() } else { allowed_hosts.join(", ") };
    Err(Error::Forbidden(format!(
        "the service identity token is only sent to SERVICE_IDENTITY_ALLOWED_HOSTS ({configured}), not {host}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_addresses() {
        for (ip, public) in [
            ("8.8.8.8", true),
            ("93.184.216.34", true),
            ("2606:4700::1111", true),
            ("64:ff9b::808:808", true),
            ("127.0.0.1", false),
            ("10.0.0.5", false),
            ("172.16.0.1", false),
            ("192.168.1.1", false),
            ("169.254.169.254", false),
            ("100.64.0.1", false),
            ("100.127.255.255", false),
            ("192.0.0.8", false),
            ("198.18.0.1", false),
            ("203.0.113.9", false),
            ("224.0.0.1", false),
            ("255.255.255.255", false),
            ("0.0.0.0", false),
            ("::", false),
            ("::1", false),
            ("::ffff:169.254.169.254", false),
            ("::ffff:10.0.0.1", false),
            ("::7f00:1", false),
            ("2002:7f00:1::", false),
            ("2002:a9fe:a9fe::", false),
            ("64:ff9b::a9fe:a9fe", false),
            ("2001:db8::1", false),
            ("2001::1", false),
            ("fe80::1", false),
            ("fc00::1", false),
            ("fd00:ec2::254", false),
            ("ff02::1", false),
        ] {
            assert_eq!(is_public(ip.parse().unwrap()), public, "{ip}");
        }
    }

    #[test]
    fn matches_hosts_and_subdomains_only() {
        for (host, pattern, expected) in [
            ("airteam.cloud", "airteam.cloud", true),
            ("AFP.airteam.cloud.", "airteam.cloud", true),
            ("afp.airteam.cloud", "*.airteam.cloud", true),
            ("afp.airteam.cloud", ".airteam.cloud", true),
            ("evilairteam.cloud", "airteam.cloud", false),
            ("airteam.cloud.attacker.example", "airteam.cloud", false),
            ("x.example", "", false),
            ("x.example", "*", false),
            ("", "x.example", false),
        ] {
            assert_eq!(host_matches(host, &[pattern]), expected, "{host} ~ {pattern}");
        }
    }

    #[test]
    fn refuses_targets_without_dns() {
        let policy = EgressPolicy::default();
        for url in [
            "http://169.254.169.254/computeMetadata/v1/instance/service-accounts/default/token",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://METADATA.google.internal./",
            "http://metadata/computeMetadata/v1/",
            "http://metadata.region.internal/",
            "http://[::ffff:169.254.169.254]/",
            "http://127.0.0.1:8000/api/v1/workflows",
            "http://2130706433/",
            "http://0x7f.1/",
            "http://10.0.0.5/",
            "http://[::1]/",
            "http://0.0.0.0/",
            "file:///etc/passwd",
            "ftp://example.com/",
        ] {
            let got = policy.check_url_text(&url.parse().unwrap());
            assert!(matches!(got, Err(Error::Forbidden(_))), "{url}: {got:?}");
        }
        assert!(policy.check_url_text(&"https://api.example/x".parse().unwrap()).is_ok());
    }

    #[test]
    fn the_allow_list_opens_private_but_never_link_local() {
        let policy = EgressPolicy { allowed_internal_hosts: vec!["svc.cluster.local".into(), "10.1.1.1".into()] };
        let check = |ip: &str, host: &str| policy.check_ip(ip.parse().unwrap(), host);
        assert!(check("10.12.0.7", "x.svc.cluster.local").is_ok());
        assert!(check("10.1.1.1", "10.1.1.1").is_ok());
        assert!(check("10.12.0.7", "other.local").is_err());
        for ip in ["169.254.169.254", "::ffff:169.254.169.254", "fe80::1", "fd00:ec2::254"] {
            assert!(check(ip, "x.svc.cluster.local").is_err(), "{ip}");
        }
    }

    #[test]
    fn binds_minted_credentials_to_hosts() {
        assert!(check_google_target("https://sheets.googleapis.com/v4/x").is_ok());
        assert!(check_google_target("https://attacker.example/").is_err());
        assert!(check_google_target("https://googleapis.com.attacker.example/").is_err());
        let allowed = vec!["airteam.cloud".to_owned()];
        assert!(check_service_identity_target("https://afp.airteam.cloud/x", &allowed).is_ok());
        assert!(check_service_identity_target("https://airteam.cloud.attacker.example/", &allowed).is_err());
        let refused = check_service_identity_target("https://attacker.example/", &[]).unwrap_err();
        assert!(refused.to_string().contains("none configured"));
    }
}
