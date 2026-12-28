use std::sync::Arc;
use std::time::Duration;

use reqwest::Method;
use serde::Serialize;

use carrier_core::{Error, Value};
use carrier_net::HttpClient;

use crate::credentials::{Credentials, DRIVE_METADATA_SCOPE};
use crate::text::clip;

const SPREADSHEET: &str = "application/vnd.google-apps.spreadsheet";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Ok,
    /// Neither a Drive link nor a file id.
    Invalid,
    /// A document of another kind.
    WrongType,
    /// Almost always: not shared with the service account yet.
    NoAccess,
    NotConfigured,
    Error,
}

/// A Drive file as the backend's service account sees it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolvedFile {
    pub status: FileStatus,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_edit: Option<bool>,
    /// The address to share the document with; empty when there is none.
    pub service_account: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Spreadsheet,
    Document,
    Presentation,
    Unknown,
}

fn is_id(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Kind and id of a pasted Drive link or bare file id.
fn parse(text: &str) -> Option<(Kind, &str)> {
    let text = text.trim();
    for (marker, kind) in [
        ("/spreadsheets/d/", Kind::Spreadsheet),
        ("/document/d/", Kind::Document),
        ("/presentation/d/", Kind::Presentation),
    ] {
        if let Some((_, rest)) = text.split_once(marker) {
            let id = &rest[..rest.find(|c| !is_id(c)).unwrap_or(rest.len())];
            if !id.is_empty() {
                return Some((kind, id));
            }
        }
    }
    (text.len() >= 16 && text.chars().all(is_id)).then_some((Kind::Unknown, text))
}

/// Looks up Drive files.
#[derive(Clone)]
pub struct GoogleFiles {
    client: HttpClient,
    credentials: Arc<Credentials>,
    endpoint: String,
}

impl GoogleFiles {
    pub fn new(client: HttpClient, credentials: Arc<Credentials>) -> Self {
        Self { client, credentials, endpoint: "https://www.googleapis.com/drive/v3/files".into() }
    }

    /// Talk to another Drive endpoint.
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: &str) -> Self {
        endpoint.trim_end_matches('/').clone_into(&mut self.endpoint);
        self
    }

    /// Look a pasted spreadsheet link up as the service account. Only that
    /// proves access: a document its user can open may be closed to the
    /// backend. Failures are statuses, "not shared yet" being the usual first
    /// answer.
    pub async fn resolve(&self, reference: &str) -> ResolvedFile {
        let service_account = self.credentials.workspace_email().unwrap_or_default().to_owned();
        let mut file = ResolvedFile {
            status: FileStatus::Ok,
            error: None,
            file_id: None,
            name: None,
            mime_type: None,
            can_edit: None,
            service_account,
        };
        if let Err((status, error)) = self.fill(&mut file, reference).await {
            file.status = status;
            file.error = Some(error);
        }
        file
    }

    async fn fill(&self, file: &mut ResolvedFile, reference: &str) -> Result<(), (FileStatus, String)> {
        let failed = |error: String| (FileStatus::Error, error);
        let Some((kind, id)) = parse(reference) else {
            return Err((
                FileStatus::Invalid,
                "That is not a Google Drive link or file id. Paste the spreadsheet's URL from the browser address bar."
                    .into(),
            ));
        };
        file.file_id = Some(id.to_owned());
        let other = match kind {
            Kind::Document => Some("a Google Doc"),
            Kind::Presentation => Some("a Google Slides presentation"),
            Kind::Spreadsheet | Kind::Unknown => None,
        };
        if let Some(other) = other {
            return Err((
                FileStatus::WrongType,
                format!(
                    "That link points at {other}, not a Google Sheet. Open the spreadsheet and copy its URL instead."
                ),
            ));
        }

        // This token can read names and types, never a cell.
        let token = self.credentials.workspace_token(&[DRIVE_METADATA_SCOPE.to_owned()]).await.map_err(|error| {
            file.file_id = None;
            let configured = !file.service_account.is_empty();
            (if configured { FileStatus::Error } else { FileStatus::NotConfigured }, error.to_string())
        })?;
        // Without `supportsAllDrives` a file in a shared drive is a 404.
        let query = [("fields", "id,name,mimeType,capabilities/canEdit"), ("supportsAllDrives", "true")];
        let request = self.client.request(Method::GET, &format!("{}/{id}", self.endpoint)).query(&query);
        let sent = self.client.send(request.bearer_auth(token).timeout(Duration::from_secs(15))).await;
        let response = sent.map_err(|error| failed(format!("Could not reach the Drive API: {error}")))?;
        let status = response.status().as_u16();
        if matches!(status, 403 | 404) {
            tracing::info!(file = id, status, "Drive file is not visible to the service account");
            let account = match file.service_account.as_str() {
                "" => "The backend service account",
                account => account,
            };
            return Err((
                FileStatus::NoAccess,
                format!(
                    "{account} cannot see that document yet. Share it with that address (Editor, to allow writes) and \
                     verify again."
                ),
            ));
        }
        let body =
            response.text().await.map_err(|e| failed(Error::Upstream(e.without_url().to_string()).to_string()))?;
        if status >= 400 {
            return Err(failed(format!("Drive API returned {status}: {}", clip(&body, 500))));
        }
        let answer: Value =
            serde_json::from_str(&body).map_err(|_| failed("Drive API returned a non-JSON response".into()))?;
        let text = |field: &str| answer.get(field).and_then(Value::as_str).unwrap_or_default().to_owned();
        let (name, mime_type) = (text("name"), text("mimeType"));
        let wrong = (mime_type != SPREADSHEET).then(|| {
            let kind = if mime_type.is_empty() { "unknown" } else { &mime_type };
            let shown = if name.is_empty() { id } else { &name };
            (FileStatus::WrongType, format!("'{shown}' is a {kind} file, not a Google Sheet."))
        });
        file.name = Some(name);
        file.mime_type = Some(mime_type);
        if let Some(wrong) = wrong {
            return Err(wrong);
        }
        file.file_id = Some(text("id")).filter(|id| !id.is_empty()).or(file.file_id.take());
        file.can_edit = Some(answer.pointer("/capabilities/canEdit").and_then(Value::as_bool).unwrap_or(false));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_links_and_ids() {
        for (text, expected) in [
            ("https://docs.google.com/spreadsheets/d/abc_1-2/edit#gid=0", Some((Kind::Spreadsheet, "abc_1-2"))),
            ("https://docs.google.com/document/d/xyz/edit", Some((Kind::Document, "xyz"))),
            ("https://docs.google.com/presentation/d/p1", Some((Kind::Presentation, "p1"))),
            (" 1AbCdEfGhIjKlMnOpQ ", Some((Kind::Unknown, "1AbCdEfGhIjKlMnOpQ"))),
            ("short", None),
            ("https://example.com/", None),
            ("", None),
        ] {
            assert_eq!(parse(text), expected, "{text}");
        }
    }
}
