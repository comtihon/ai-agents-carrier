//! Git over HTTPS as the GitHub App, for repositories carrier itself reads and
//! writes.

use carrier_core::{Error, Result};
use url::Url;

use super::settings::GitHub;
use super::tokens::Permissions;

const CONTENTS: &str = "contents";

/// `owner/name` in the path of a clone URL.
fn full_name(url: &Url) -> Option<String> {
    let path = url.path().trim_matches('/');
    let (owner, name) = path.split_once('/')?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    let allowed = |part: &str| {
        let known = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        !matches!(part, "" | "." | "..") && part.chars().all(known)
    };
    (allowed(owner) && allowed(name)).then(|| format!("{owner}/{name}"))
}

impl GitHub {
    /// `owner/name` of the repository at `url`. Refused unless it is on the
    /// GitHub the App belongs to: its tokens go nowhere else.
    pub(crate) async fn repository_at(&self, url: &str) -> Result<String> {
        let web = self.require().await?.web_url.clone();
        let (Ok(url), Ok(home)) = (Url::parse(url), Url::parse(&web)) else {
            return Err(Error::Invalid(
                "the GitHub App needs a repository URL like https://github.com/owner/name".into(),
            ));
        };
        if url.origin() != home.origin() {
            return Err(Error::Invalid(format!("the GitHub App only works for repositories on {web}")));
        }
        full_name(&url).ok_or_else(|| Error::Invalid(format!("the repository URL is not {web}/owner/name")))
    }

    /// A short-lived token for the files of the one repository at `url`.
    pub(crate) async fn git_token(&self, url: &str, write: bool) -> Result<String> {
        let repository = [self.repository_at(url).await?];
        let level = if write { "write" } else { "read" };
        // A token with less than asked for would only fail at the push.
        let granted = if write { self.granted_permissions(&repository).await } else { None };
        if granted.is_some_and(|granted| !matches!(granted.get(CONTENTS).map(String::as_str), Some("write" | "admin")))
        {
            return Err(Error::Forbidden(
                "the GitHub App may not write files: give it the permission 'Contents: read and write'".into(),
            ));
        }
        let wanted = Permissions::from([(CONTENTS.to_owned(), level.to_owned())]);
        self.installation_token(&repository, &wanted).await.map_err(|error| match error {
            // What GitHub answers for a repository the installation leaves out.
            Error::Upstream(why) | Error::Invalid(why) | Error::NotFound(why) if why.contains("HTTP 422") => {
                let name = &repository[0];
                Error::Forbidden(format!("the GitHub App has no access to {name}: add it to the App's installation"))
            }
            other => other,
        })
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::super::fixture::Hub;
    use super::*;

    const MINT: &str = "POST /app/installations/42/access_tokens";

    #[tokio::test]
    async fn a_token_reaches_the_files_of_one_repository() {
        let hub = Hub::start().await;
        let url = format!("{}/acme/api.git", hub.api.url());
        for (write, level) in [(false, "read"), (true, "write")] {
            let before = hub.api.bodies(MINT).await.len();
            assert_eq!(hub.github.git_token(&url, write).await.unwrap(), "ghs_inst42");
            let bodies = hub.api.bodies(MINT).await;
            assert_eq!(bodies[before..], [json!({"repositories": ["api"], "permissions": {"contents": level}})]);
        }
    }

    #[tokio::test]
    async fn tokens_stay_on_the_github_of_the_app() {
        let hub = Hub::start().await;
        let home = hub.api.url();
        for url in
            ["https://evil.example/acme/api.git", "https://github.com.evil.example/acme/api", "git@github.com:a/b"]
        {
            assert!(matches!(hub.github.git_token(url, false).await, Err(Error::Invalid(_))), "{url}");
        }
        for path in ["", "/acme", "/acme/", "/acme/api/tree", "/acme/a%2Fb", "/acme/.git"] {
            let refused = hub.github.git_token(&format!("{home}{path}"), false).await;
            assert!(matches!(refused, Err(Error::Invalid(_))), "{path}: {refused:?}");
        }
        assert!(hub.api.bodies(MINT).await.is_empty());
        let blank = Hub::blank(Default::default()).await;
        assert!(blank.github.repository_at(&format!("{home}/acme/api")).await.is_err());
    }

    #[tokio::test]
    async fn refusals_say_what_to_change() {
        let hub = Hub::start().await;
        let url = format!("{}/acme/api", hub.api.url());
        hub.api.on(MINT, 422, json!({"message": "no access"}));
        let refused = hub.github.git_token(&url, false).await.unwrap_err();
        assert!(refused.to_string().contains("no access to acme/api"), "{refused:?}");

        let hub = Hub::start().await;
        let url = format!("{}/acme/api", hub.api.url());
        hub.api.on("GET /app/installations/42", 200, json!({"id": 42, "permissions": {"contents": "read"}}));
        let refused = hub.github.git_token(&url, true).await.unwrap_err();
        assert!(refused.to_string().contains("Contents: read and write"), "{refused:?}");
        hub.github.git_token(&url, false).await.unwrap();
    }
}
