//! Keeps a stored secret on the host it was entered for.
//!
//! Without a binding, anyone allowed to edit or try a data source could point
//! its `base_url` at their own server and be sent the secret. The binding is
//! set by carrier on every save, never taken from the caller.

use carrier_core::{Error, Result};
use url::Url;

/// Lower-case host of `url`; empty for one that cannot be parsed, which
/// therefore binds to nothing.
pub fn url_host(url: &str) -> String {
    let host = Url::parse(url.trim()).ok().and_then(|u| u.host_str().map(str::to_lowercase));
    host.map(|h| h.trim_start_matches('[').trim_end_matches(']').to_owned()).unwrap_or_default()
}

/// Whether both URLs lead to the same server: scheme, host and port. Never
/// true for one that names no host.
///
/// This is the limit within which a stored secret may move. The path is no
/// part of it: every operation of a definition chooses its own.
pub fn same_origin(a: &str, b: &str) -> bool {
    let origin = |url: &str| Url::parse(url.trim()).ok().filter(Url::has_host).map(|u| u.origin());
    origin(a).is_some_and(|a| a.is_tuple() && Some(a) == origin(b))
}

/// Refuse to send a stored secret to a host other than its binding.
///
/// `None`: it was never saved, the caller typed it for this URL. An empty
/// binding is that of an address without a host; it allows nothing, because
/// the next edit could turn it into any address.
pub fn check_secret_target(bound_host: Option<&str>, url: &str) -> Result<()> {
    let Some(bound) = bound_host else { return Ok(()) };
    let host = url_host(url);
    if !host.is_empty() && host == bound.to_lowercase() {
        return Ok(());
    }
    let bound = if bound.is_empty() { "an address without a host" } else { bound };
    let target = if host.is_empty() { "an unparsable URL" } else { &host };
    Err(Error::Forbidden(format!(
        "this data source's credential was entered for {bound}; it is not sent to {target}. Enter the credential \
         again to use it with the new address."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_secret_stays_on_its_host() {
        let bound = url_host("https://API.lexoffice.io/v1");
        assert_eq!(bound, "api.lexoffice.io");
        for (bound, url, allowed) in [
            (Some(bound.as_str()), "https://api.lexoffice.io/v2", true),
            (Some("API.lexoffice.io"), "https://api.lexoffice.io", true),
            (Some(&bound), "https://attacker.example", false),
            (Some(&bound), "https://api.lexoffice.io.attacker.example", false),
            (Some(&bound), "not a url", false),
            (Some(""), "https://attacker.example", false),
            (Some(""), "https:", false),
            (None, "https://typed.example", true),
        ] {
            assert_eq!(check_secret_target(bound, url).is_ok(), allowed, "{bound:?} {url}");
        }
    }

    #[test]
    fn an_origin_is_scheme_host_and_port() {
        for (a, b, same) in [
            ("https://a.example/v1", "https://A.example:443/v2?x=1", true),
            ("https://a.example", "http://a.example", false),
            ("https://a.example", "https://a.example:8443", false),
            ("https://a.example", "https://a.example@b.example", false),
            ("https://a.example", "https://b.a.example", false),
            ("https:", "https:/a.example", false),
            ("https:", "https:", false),
            ("", "", false),
            ("data:x", "data:x", false),
        ] {
            assert_eq!(same_origin(a, b), same, "{a} {b}");
        }
    }
}
