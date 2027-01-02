//! The runs of sessions, for whoever starts them. Nobody's access is checked
//! here: these are for the assistant, about the session it answers in.

use super::*;
use crate::run::SessionRun;

impl Chats {
    /// The runs that were started for the session, the latest last.
    pub async fn runs_of(&self, session: &str) -> Result<Vec<SessionRun>> {
        Ok(self.open(session).await?.chat.look().await?.runs)
    }

    /// Note a run that is about to start, unless `most` go on already. First
    /// this, then the start: so there is no run its session does not know.
    pub async fn add_run(&self, session: &str, run_id: &str, title: &str, most: usize) -> Result<()> {
        let open = self.open(session).await?;
        open.chat.add_run(run_id, title, most).await?;
        self.tell(&open);
        Ok(())
    }

    /// It did not start after all.
    pub async fn forget_run(&self, session: &str, run_id: &str) -> Result<()> {
        self.open(session).await?.chat.forget_run(run_id).await
    }

    /// Whether the assistant is about to stop it itself. Then it need not be
    /// told that the run ended, unless with a result.
    pub async fn stops_run(&self, session: &str, run_id: &str, is_stopped: bool) -> Result<()> {
        self.open(session).await?.chat.stops_run(run_id, is_stopped).await
    }

    pub(super) async fn answer_run(
        &self,
        caller: &Caller,
        chat: &Chat,
        run_id: &str,
        request: &str,
        entry: &str,
        answer: &Answer,
    ) -> Result<Entry> {
        let by = name_of(caller);
        if let Some(given) = chat.check_answer(entry, answer, &by).await? {
            return Ok(given);
        }
        self.backend.answer_run(caller, run_id, request, answer).await?;
        match chat.answer(entry, answer, &by).await {
            // The run went on at once, and whoever follows it saw that first.
            Err(Error::Conflict(_)) => chat.entry(entry).await,
            answered => answered,
        }
    }
}
