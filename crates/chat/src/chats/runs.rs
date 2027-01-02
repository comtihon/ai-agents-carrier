//! The runs of sessions, for whoever starts them. Nobody's access is checked
//! here: these are for the assistant, about the session it answers in.

use super::*;
use crate::run::SessionRun;

const NOT_THEIRS: &str = "This work belongs to somebody else in this chat, and you may not decide about it.";

/// The question of a run.
pub(super) struct Asked<'a> {
    pub run: &'a str,
    pub request: &'a str,
    pub entry: &'a str,
    /// Whoever answers asked for the run.
    pub is_theirs: bool,
}

impl Chats {
    /// The runs that were started for the session, the latest last.
    pub async fn runs_of(&self, session: &str) -> Result<Vec<SessionRun>> {
        Ok(self.open(session).await?.chat.look().await?.runs)
    }

    /// Note a run that is about to start, unless `most` go on already. First
    /// this, then the start: so there is no run its session does not know.
    /// `by`: who asked for it, by id; see [`SessionRun::by`].
    pub async fn add_run(&self, session: &str, by: Option<&str>, run_id: &str, title: &str, most: usize) -> Result<()> {
        let open = self.open(session).await?;
        open.chat.add_run(by, run_id, title, most).await?;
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
        Asked { run: run_id, request, entry, is_theirs }: Asked<'_>,
        answer: &Answer,
    ) -> Result<Entry> {
        let by = Person::acting(caller);
        if let Some(given) = chat.check_answer(entry, answer, &by).await? {
            return Ok(given);
        }
        match self.rules.backend.answer_run(caller, run_id, request, answer).await {
            Ok(()) => {}
            // They see the question, so this is no secret.
            Err(Error::NotFound(_)) if !is_theirs => return Err(Error::Forbidden(NOT_THEIRS.into())),
            // Somebody was faster: show what they said, and say who it was.
            Err(error @ Error::Conflict(_)) => {
                self.catch_up(chat, run_id).await?;
                return chat.check_answer(entry, answer, &by).await?.ok_or(error);
            }
            Err(error) => return Err(error),
        }
        match chat.answer(entry, answer, &by).await {
            // The run went on at once, and whoever follows it saw that first.
            Err(Error::Conflict(_)) => chat.entry(entry).await,
            answered => answered,
        }
    }

    /// What became of a run, without waiting for whoever follows it.
    async fn catch_up(&self, chat: &Chat, run_id: &str) -> Result<()> {
        let stored = chat.stored().await?;
        let Some(run) = stored.runs.iter().find(|run| run.run_id == run_id && !run.is_over) else { return Ok(()) };
        match self.rules.backend.look_at_run(run).await? {
            Some(report) => chat.follow_run(run_id, &report).await,
            None => Ok(()),
        }
    }
}
