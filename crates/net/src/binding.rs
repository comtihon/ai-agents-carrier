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

/// The stored version of a definition that holds a secret.
#[derive(Debug, Clone, Copy)]
pub struct StoredBinding<'a> {
    /// Whether the secret being saved is the stored one.
    pub same_secret: bool,
    pub bound_host: Option<&'a str>,
    pub base_url: &'a str,
}

/// The host a secret is bound to when it is saved: an unchanged secret keeps
/// its binding even if `base_url` moved, a new one binds to the new address.
pub fn bound_host_on_save(base_url: &str, stored: Option<StoredBinding<'_>>) -> String {
    match stored {
        Some(s) if s.same_secret => match s.bound_host {
            Some(host) if !host.is_empty() => host.to_owned(),
            _ => url_host(s.base_url),
        },
        _ => url_host(base_url),
    }
}

/// Refuse to send a stored secret to a host other than its binding. No
/// binding means it was never saved: the caller typed the secret themselves.
pub fn check_secret_target(bound_host: Option<&str>, url: &str) -> Result<()> {
    let Some(bound) = bound_host.filter(|b| !b.is_empty()) else { return Ok(()) };
    let host = url_host(url);
    if host == bound.to_lowercase() {
        return Ok(());
    }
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
        let bound = bound_host_on_save("https://API.lexoffice.io/v1", None);
        assert_eq!(bound, "api.lexoffice.io");
        let stored =
            StoredBinding { same_secret: true, bound_host: Some(&bound), base_url: "https://api.lexoffice.io/v1" };
        let moved = bound_host_on_save("https://attacker.example", Some(stored));
        assert_eq!(moved, "api.lexoffice.io");
        assert!(check_secret_target(Some(&moved), "https://attacker.example").is_err());
        assert!(check_secret_target(Some(&moved), "not a url").is_err());

        let fresh = bound_host_on_save("https://other.example", Some(StoredBinding { same_secret: false, ..stored }));
        assert_eq!(fresh, "other.example");
        assert!(check_secret_target(Some(&fresh), "https://other.example/x").is_ok());
    }

    #[test]
    fn a_document_without_a_binding_binds_to_its_stored_host() {
        let stored = StoredBinding { same_secret: true, bound_host: None, base_url: "https://api.hubapi.com" };
        assert_eq!(bound_host_on_save("https://attacker.example", Some(stored)), "api.hubapi.com");
    }
}
