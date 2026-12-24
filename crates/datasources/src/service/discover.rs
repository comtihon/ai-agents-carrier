use serde::{Deserialize, Serialize};

use carrier_core::model::Caller;
use carrier_core::{Error, Result, Value};

use super::DataSourceService;
use crate::discovery::{self, Probe, MAX_SPEC_BYTES};
use crate::model::{DataSourceAuth, SourceKind};
use crate::sheets::{self, google_sheets_template, ResolvedFile, SheetProbe};
use crate::spec::{self, ImportedOperation, Specification};

const fn first_row() -> i64 {
    1
}

fn sheets_source() -> String {
    "google-sheets".into()
}

/// Body of `POST /datasources/google/probe-sheet`.
#[derive(Debug, Clone, Deserialize)]
pub struct SheetProbeRequest {
    pub file_id: String,
    /// Title of the tab; the first one by default.
    #[serde(default)]
    pub sheet: Option<String>,
    #[serde(default = "first_row")]
    pub header_row: i64,
    /// The stored source whose credential is used.
    #[serde(default = "sheets_source")]
    pub source_id: String,
}

/// A spreadsheet that cannot be read is an answer, not a failure of the
/// request: usually nobody has shared it yet.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SheetProbeReply {
    Ok {
        /// Always null.
        error: Option<String>,
        #[serde(flatten)]
        probe: Box<SheetProbe>,
    },
    Error {
        error: String,
    },
}

impl DataSourceService {
    async fn auth(&self, raw: Option<&Value>, url: &str) -> Result<DataSourceAuth> {
        match raw {
            Some(raw) => self.parts.credentials.accept(raw, url, None).await,
            None => Ok(DataSourceAuth::None),
        }
    }

    /// `POST /datasources/probe`: whether an API answers and takes the
    /// credential. Only a GraphQL endpoint is asked for its schema.
    pub async fn probe(&self, base_url: &str, kind: SourceKind, auth: Option<&Value>) -> Result<Probe> {
        let auth = self.auth(auth, base_url).await?;
        Ok(discovery::probe(&self.parts.client, &self.parts.credentials, base_url, kind, &auth).await)
    }

    /// `POST /datasources/schema/fetch`: the operations a specification at
    /// `schema_url` describes. Nothing is stored.
    pub async fn fetch_schema(
        &self,
        schema_url: &str,
        kind: SourceKind,
        auth: Option<&Value>,
    ) -> Result<Specification> {
        let auth = self.auth(auth, schema_url).await?;
        discovery::fetch_schema(&self.parts.client, &self.parts.credentials, schema_url, kind, &auth).await
    }

    /// `POST /datasources/schema/upload`. The kind of document is recognised
    /// by its content. A body over [`MAX_SPEC_BYTES`] is for the route to
    /// answer with 413 and this message.
    pub fn parse_schema(&self, raw: &[u8], filename: Option<&str>) -> Result<Specification> {
        if raw.len() > MAX_SPEC_BYTES {
            return Err(Error::Invalid(format!("Specification is larger than {} MB", MAX_SPEC_BYTES / (1024 * 1024))));
        }
        let source = filename.filter(|f| !f.is_empty()).unwrap_or("uploaded specification");
        spec::parse(raw, source, spec::MAX_IMPORTED)
    }

    /// `POST /datasources/google/resolve`.
    pub async fn resolve_google_file(&self, reference: &str) -> ResolvedFile {
        self.files.resolve(reference).await
    }

    /// `GET /datasources/google/sheets-template`: a source ready to be created.
    pub fn sheets_template(&self) -> Value {
        google_sheets_template(self.parts.credentials.workspace_email())
    }

    /// `POST /datasources/google/probe-sheet`: what the binding form is built
    /// from.
    pub async fn probe_sheet(&self, caller: &Caller, request: &SheetProbeRequest) -> Result<SheetProbeReply> {
        let id = &request.source_id;
        let source = self.scoped.find(caller, id).await?.ok_or_else(|| {
            Error::NotFound(format!(
                "Data source '{id}' not found — create the Google Sheets source before probing a spreadsheet"
            ))
        })?;
        self.parts.credentials.check_principal(&source.auth)?;
        let (file, sheet) = (&request.file_id, request.sheet.as_deref());
        let probed = sheets::probe(&self.parts.executor, &source.into(), file, sheet, request.header_row).await;
        Ok(match probed {
            Ok(probe) => SheetProbeReply::Ok { error: None, probe: Box::new(probe) },
            Err(error) => SheetProbeReply::Error { error: error.to_string() },
        })
    }
}

impl Specification {
    /// The named operations, in the order asked for. The refusal lists what
    /// there is.
    pub fn select(&self, names: &[&str]) -> Result<Vec<&ImportedOperation>> {
        const LISTED: usize = 40;
        let find = |name: &&str| self.operations.iter().find(|op| op.name == **name);
        let missing: Vec<&str> = names.iter().filter(|name| find(name).is_none()).copied().collect();
        if missing.is_empty() {
            return Ok(names.iter().filter_map(find).collect());
        }
        let available: Vec<&str> = self.operations.iter().take(LISTED).map(|op| op.name.as_str()).collect();
        let more = if self.operations.len() > LISTED { " …" } else { "" };
        Err(Error::Invalid(format!(
            "Unknown operation(s): {}. Available: {}{more}",
            missing.join(", "),
            available.join(", ")
        )))
    }
}
