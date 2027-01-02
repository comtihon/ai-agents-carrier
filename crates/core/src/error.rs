/// The one application error. Each variant maps to one HTTP status, so every
/// surface (REST, MCP tools, chat agent) reports a refusal the same way.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// 400
    #[error("{0}")]
    BadRequest(String),
    /// 401
    #[error("{0}")]
    Unauthorized(String),
    /// 403
    #[error("{0}")]
    Forbidden(String),
    /// 404
    #[error("{0}")]
    NotFound(String),
    /// 409
    #[error("{0}")]
    Conflict(String),
    /// 422
    #[error("{0}")]
    Invalid(String),
    /// 429: a rate limit, or a runtime out of quota or credits.
    #[error("{0}")]
    Exhausted(String),
    /// 503: not configured, or a dependency is down; worth another try.
    #[error("{0}")]
    Unavailable(String),
    /// 502: an upstream service answered with an error.
    #[error("{0}")]
    Upstream(String),
    /// 500: logged with its text; clients get a generic message.
    #[error("{0}")]
    Internal(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn internal(error: impl std::fmt::Display) -> Self {
        Self::Internal(error.to_string())
    }

    pub fn not_found(kind: &str, id: &str) -> Self {
        Self::NotFound(format!("{kind} '{id}' not found"))
    }

    /// The same refusal in other words.
    #[must_use]
    pub fn map_text(self, change: impl FnOnce(&str) -> String) -> Self {
        let text = change(&self.to_string());
        match self {
            Self::BadRequest(_) => Self::BadRequest(text),
            Self::Unauthorized(_) => Self::Unauthorized(text),
            Self::Forbidden(_) => Self::Forbidden(text),
            Self::NotFound(_) => Self::NotFound(text),
            Self::Conflict(_) => Self::Conflict(text),
            Self::Invalid(_) => Self::Invalid(text),
            Self::Exhausted(_) => Self::Exhausted(text),
            Self::Unavailable(_) => Self::Unavailable(text),
            Self::Upstream(_) => Self::Upstream(text),
            Self::Internal(_) => Self::Internal(text),
        }
    }

    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

impl From<Error> for carrier_graph::NodeError {
    fn from(error: Error) -> Self {
        if error.is_transient() {
            Self::Transient(error.to_string())
        } else {
            Self::Fatal(error.to_string())
        }
    }
}
