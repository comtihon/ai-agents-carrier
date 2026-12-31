//! Going on in a session the agent had before: after an interruption of the
//! step, or of the connection.

use super::*;

/// Why a session cannot be continued.
const NO_WAY_BACK: &str = "it offers neither loadSession nor sessionCapabilities.resume";

/// The method that takes up an earlier session. `session/load` also replays
/// the conversation, which carrier ignores; it comes first because it is what
/// carrier has always used where there is a choice.
fn method(capabilities: &Value) -> Option<&'static str> {
    if capabilities["loadSession"] == true {
        Some("session/load")
    } else if capabilities["sessionCapabilities"]["resume"].is_object() {
        Some("session/resume")
    } else {
        None
    }
}

impl Session<'_> {
    /// Take up `session_id` with `method`; both have the same parameters, and
    /// answer with the session's options.
    async fn load(&mut self, method: &str, session_id: &str) -> Result<Result<Value, AcpError>> {
        let mut params = self.session_params().await?;
        params.insert("sessionId".into(), session_id.into());
        self.view.loading = true;
        let loaded = self.call(method, params.into(), minutes(15)).await;
        self.view.loading = false;
        Ok(loaded)
    }

    /// Go on in an earlier attempt's session. When that is impossible, false,
    /// with a connection a new session can be opened on.
    pub(super) async fn reload(&mut self, session_id: &str) -> Result<bool> {
        let Some(method) = method(&self.capabilities) else {
            self.note(format!("the agent cannot continue its earlier session ({NO_WAY_BACK}); starting a new one"))
                .await;
            return Ok(false);
        };
        let session = match self.load(method, session_id).await? {
            Ok(session) => session,
            Err(error) => {
                self.note(format!("earlier session could not be continued ({method}: {error}); starting a new one"))
                    .await;
                if !matches!(error, AcpError::Method { .. }) {
                    // The connection may be out of step.
                    if let Some(link) = self.link.take() {
                        link.shut_down().await;
                    }
                    self.connect().await?;
                }
                return Ok(false);
            }
        };
        self.session_id = session_id.to_owned();
        self.set_mode().await?;
        self.set_options(false).await?;
        self.set_model(&session, false).await?;
        self.note(format!("▶ resumed the session of the earlier attempt ({session_id})")).await;
        Ok(true)
    }

    /// Make sure of a live connection to the session after a pause.
    pub(super) async fn reconnect(&mut self) -> Result<()> {
        match &self.link {
            Some(link) if link.connection.lost().is_none() => return Ok(()),
            _ => {}
        }
        if let Some(link) = self.link.take() {
            link.connection.close().await;
        }
        self.connect().await?;
        let Some(method) = method(&self.capabilities) else {
            return Err(self
                .job
                .error(format!("the agent's connection was lost and its session cannot be continued: {NO_WAY_BACK}")));
        };
        let session_id = self.session_id.clone();
        let session = self.load(method, &session_id).await?.map_err(|e| self.failed(e))?;
        self.set_mode().await?;
        self.set_options(false).await?;
        self.set_model(&session, false).await
    }
}
