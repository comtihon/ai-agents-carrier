//! Which repository URLs and refs are allowed.

use carrier_core::{Error, Result};
use carrier_net::EgressPolicy;
use url::{Host, Url};

/// `file` for the repositories of tests.
pub(super) const PROTOCOLS: &[&str] =
    if cfg!(any(test, feature = "test-upstreams")) { &["https", "ssh", "file"] } else { &["https", "ssh"] };

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scheme {
    Https,
    Ssh,
    File,
}

/// A checked repository URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub url: String,
    pub scheme: Scheme,
    /// Lower case.
    pub host: String,
    pub port: Option<u16>,
}

fn invalid<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Invalid(message.into()))
}

/// `user@host:path`.
fn scp_like(url: &str) -> Option<(&str, &str)> {
    let word = |text: &str, extra: &str| {
        !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
    };
    let (user, rest) = url.split_once('@')?;
    let (host, path) = rest.split_once(':')?;
    (word(user, "._-") && word(host, ".-") && !path.is_empty()).then_some((host, path))
}

impl Target {
    pub fn parse(url: &str) -> Result<Self> {
        let url = url.trim();
        if url.is_empty() || url.starts_with('-') || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return invalid("the repository URL is empty or contains spaces/control characters");
        }
        if let Some((host, path)) = scp_like(url) {
            if path.starts_with('-') || host.starts_with('-') {
                return invalid("invalid repository path");
            }
            return Ok(Self { url: url.to_owned(), scheme: Scheme::Ssh, host: host.to_lowercase(), port: None });
        }
        let parsed = Url::parse(url).ok();
        let name = parsed.as_ref().map_or("?", Url::scheme);
        let scheme = match name {
            "https" => Scheme::Https,
            "ssh" => Scheme::Ssh,
            "file" if PROTOCOLS.contains(&"file") => Scheme::File,
            _ => return invalid(format!("URL scheme '{name}' is not allowed; use https:// or ssh://")),
        };
        let Some(parsed) = parsed.filter(|_| scheme != Scheme::File) else {
            return Ok(Self { url: url.to_owned(), scheme, host: String::new(), port: None });
        };
        if parsed.password().is_some() || (scheme == Scheme::Https && !parsed.username().is_empty()) {
            return invalid("put credentials in the repository's auth settings, not in the URL");
        }
        let host = parsed.host_str().unwrap_or_default().to_lowercase();
        if host.is_empty() || host.starts_with('-') {
            return invalid("the repository URL has no host");
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return invalid("the repository URL may not have a query or fragment");
        }
        Ok(Self { url: url.to_owned(), scheme, host, port: parsed.port() })
    }

    /// An http(s) URL with the repository's host, to bind secrets to.
    pub fn binding_url(&self) -> String {
        format!("https://{}/", self.host)
    }

    /// The address to connect to, once every address of the host passed.
    pub async fn resolve(&self, private_hosts: &[String]) -> Result<Option<String>> {
        if self.scheme == Scheme::File {
            return Ok(None);
        }
        let policy = EgressPolicy { allowed_internal_hosts: private_hosts.to_vec() };
        let ours = |error: Error| {
            Error::Invalid(error.to_string().replace("EGRESS_ALLOWED_INTERNAL_HOSTS", "DEFINITION_REPO_PRIVATE_HOSTS"))
        };
        let unresolved = |why: String| Error::Upstream(format!("cannot resolve {}: {why}", self.host));
        let url = Url::parse(&self.binding_url()).map_err(|e| unresolved(e.to_string()))?;
        policy.check_url_text(&url).map_err(ours)?;
        let name = match url.host() {
            Some(Host::Ipv6(ip)) => ip.to_string(),
            _ => self.host.clone(),
        };
        let port = self.port.unwrap_or(if self.scheme == Scheme::Https { 443 } else { 22 });
        let found = tokio::net::lookup_host((name.as_str(), port)).await.map_err(|e| unresolved(e.to_string()))?;
        let addresses: Vec<_> = found.map(|address| address.ip()).collect();
        // One bad address among good ones is a rebinding attempt.
        for ip in &addresses {
            policy.check_ip(*ip, &self.host).map_err(ours)?;
        }
        let first = addresses.first().ok_or_else(|| unresolved("no address".into()))?;
        Ok(Some(first.to_string()))
    }
}

/// Whether `text` is a full commit id.
pub(super) fn is_commit(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A branch or tag name that is safe as an argument.
pub(super) fn check_ref(name: &str) -> Result<&str> {
    let name = name.trim();
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-');
    let shape = (1..=200).contains(&name.len()) && name.chars().all(allowed);
    let odd = name.starts_with('-') || name.contains("..") || name.contains("//");
    if !shape || odd || [".lock", "/", "."].iter().any(|end| name.ends_with(end)) {
        return invalid(format!("invalid branch/tag '{name}'"));
    }
    Ok(name)
}
