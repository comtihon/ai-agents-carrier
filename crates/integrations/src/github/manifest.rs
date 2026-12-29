//! The App manifest: what carrier asks GitHub to create in one click.
//!
//! The browser posts the manifest to GitHub, the admin confirms, and GitHub
//! redirects back with a code that is exchanged for the App's credentials.

use std::collections::BTreeMap;

use carrier_core::{Error, Result};
use carrier_net::binding::url_host;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::shared::json::cut;

/// Repository permissions of the App, in the manifest's vocabulary.
/// `docs/github.md` lists the same for setting the App up by hand.
pub const APP_PERMISSIONS: [(&str, &str); 7] = [
    ("contents", "write"),
    ("pull_requests", "write"),
    ("issues", "write"),
    ("checks", "read"),
    ("statuses", "read"),
    ("metadata", "read"),
    ("vulnerability_alerts", "read"),
];

/// What a new App asks for besides. An App without it works, too.
pub const OPTIONAL_PERMISSIONS: [(&str, &str); 1] = [
    // To run the checks of a base branch again.
    ("actions", "write"),
];

/// Events the App subscribes to. GitHub always sends `installation` and
/// `installation_repositories`; they cannot be listed.
pub const APP_EVENTS: [&str; 7] =
    ["check_run", "check_suite", "pull_request", "push", "dependabot_alert", "issues", "issue_comment"];

/// GitHub refuses longer App names.
const MAX_NAME: usize = 34;
const MAX_LOGIN: usize = 39;

/// Body of `POST /integrations/github/manifest`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ManifestRequest {
    /// Organization to create the App in; blank: the admin's own account.
    pub org: Option<String>,
    /// Blank: `carrier (<host>)`.
    pub name: Option<String>,
    /// Whether any account may install it.
    pub public: bool,
    /// Needed to create an App while one is configured.
    pub replace: bool,
    /// GitHub Enterprise Server; blank: the deployment's, else github.com.
    pub web_url: Option<String>,
    /// Its API; blank: derived from `web_url`.
    pub api_url: Option<String>,
}

/// Carrier's own public URLs that go into the manifest.
#[derive(Debug, Clone, Default)]
pub struct CarrierUrls {
    /// `BASE_URL`.
    pub base: String,
    /// Receives webhook deliveries.
    pub events: String,
    /// Where GitHub sends the browser after an installation.
    pub setup: String,
    /// Where GitHub sends the browser after the App was created.
    pub manifest_callback: String,
}

/// Answer of `POST /integrations/github/manifest`: the browser posts
/// `manifest` as JSON to `post_url`.
#[derive(Debug, Clone, Serialize)]
pub struct ManifestStart {
    /// GitHub's page.
    pub post_url: String,
    /// What to post.
    pub manifest: carrier_core::Value,
}

/// The App's name: `name`, else one with carrier's host, because App names are
/// unique across GitHub.
pub(super) fn app_name(name: Option<&str>, base_url: &str) -> Result<String> {
    let name = name.unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        let host = url_host(base_url);
        let host = if host.is_empty() { "self-hosted" } else { &host };
        return Ok(format!("carrier ({})", cut(host, MAX_NAME - "carrier ()".len())));
    }
    if name.chars().count() > MAX_NAME {
        return Err(Error::Invalid(format!("GitHub App names have at most {MAX_NAME} characters")));
    }
    Ok(name)
}

/// An organization login, or the empty string for the admin's own account.
pub(super) fn organization(login: Option<&str>) -> Result<String> {
    let login = login.unwrap_or_default().trim();
    let valid = login.len() <= MAX_LOGIN
        && !login.starts_with('-')
        && !login.ends_with('-')
        && login.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid {
        return Err(Error::Invalid(format!("not a GitHub organization name: '{}'", cut(login, 80))));
    }
    Ok(login.to_owned())
}

/// The manifest. It holds no secret: GitHub generates the key and the webhook
/// secret and hands them over when the code is exchanged.
pub(super) fn build(name: &str, public: bool, urls: &CarrierUrls) -> carrier_core::Value {
    let all = APP_PERMISSIONS.iter().chain(&OPTIONAL_PERMISSIONS);
    let permissions: carrier_core::Object = all.map(|(name, level)| ((*name).to_owned(), (*level).into())).collect();
    carrier_core::json!({
        "name": name,
        "url": urls.base,
        "hook_attributes": {"url": urls.events, "active": true},
        "redirect_url": urls.manifest_callback,
        "setup_url": urls.setup,
        "setup_on_update": true,
        "public": public,
        "default_permissions": permissions,
        "default_events": APP_EVENTS,
    })
}

/// What an additional App may ask for, besides reading metadata.
const NAMED_PERMISSIONS: [&str; 7] =
    ["contents", "workflows", "pull_requests", "issues", "checks", "actions", "statuses"];

/// The permissions of an additional App.
pub(super) fn permissions(asked: &BTreeMap<String, String>) -> Result<carrier_core::Object> {
    if asked.is_empty() {
        return Err(Error::Invalid("permissions are missing: an App without any can do nothing".into()));
    }
    let mut permissions = carrier_core::Object::from_iter([("metadata".to_owned(), "read".into())]);
    for (name, level) in asked {
        // Workflows has no other level.
        let level_fits = level == "write" || level == "read" && name != "workflows";
        if !NAMED_PERMISSIONS.contains(&name.as_str()) || !level_fits {
            return Err(Error::Invalid(format!(
                "'{}: {}' is not possible: permissions are {} with read or write (workflows: write only)",
                cut(name, 40),
                cut(level, 40),
                NAMED_PERMISSIONS.join(", ")
            )));
        }
        permissions.insert(name.clone(), level.as_str().into());
    }
    Ok(permissions)
}

/// The manifest of an additional App: carrier only writes with it, so GitHub
/// has nothing to send.
pub(super) fn build_named(name: &str, permissions: &carrier_core::Object, urls: &CarrierUrls) -> carrier_core::Value {
    carrier_core::json!({
        "name": name,
        "url": urls.base,
        "redirect_url": urls.manifest_callback,
        "public": false,
        "default_permissions": permissions,
        "default_events": [],
    })
}

/// Where the browser posts the manifest.
pub(super) fn new_app_url(web_url: &str, organization: &str, state: &str) -> Result<String> {
    let path = if organization.is_empty() {
        "/settings/apps/new".to_owned()
    } else {
        format!("/organizations/{organization}/settings/apps/new")
    };
    let url = Url::parse_with_params(&format!("{web_url}{path}"), [("state", state)]);
    url.map(String::from).map_err(|e| Error::Invalid(format!("not a GitHub URL: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fit_what_github_accepts() {
        assert_eq!(app_name(None, "https://carrier.example.com").unwrap(), "carrier (carrier.example.com)");
        assert_eq!(app_name(Some("  my   app "), "").unwrap(), "my app");
        assert_eq!(app_name(Some(""), "").unwrap(), "carrier (self-hosted)");
        let long = app_name(None, &format!("https://{}.example.com", "a".repeat(60))).unwrap();
        assert_eq!(long.len(), MAX_NAME);
        assert!(app_name(Some(&"x".repeat(35)), "").is_err());
    }

    #[test]
    fn organizations_cannot_walk_the_path() {
        for (login, ok) in [("", true), ("acme-inc", true), ("-a", false), ("a-", false), ("a/b", false), ("ä", false)]
        {
            assert_eq!(organization(Some(login)).is_ok(), ok, "{login}");
        }
        assert!(organization(Some(&"a".repeat(40))).is_err());
    }

    #[test]
    fn documentation_lists_the_same_events() {
        let docs = include_str!("../../../../docs/github.md");
        for event in APP_EVENTS {
            assert!(docs.contains(event), "{event} is missing in docs/github.md");
        }
    }
}
