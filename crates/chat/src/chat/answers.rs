//! What people answer to permissions and questions.

use super::*;

impl Chat {
    /// Answer a permission or a question, once.
    pub async fn answer(&self, entry: &str, answer: &Answer, by: &Person) -> Result<Entry> {
        let _writing = self.writing.lock().await;
        let mut asked = self.transcript.entry(entry).await?;
        if answer.is_given(&asked.kind, by) {
            return Ok(asked);
        }
        answer.fill(&mut asked.kind, by)?;
        // The entry comes last. Should the process die before it, the question
        // is still open and can be answered again; the other way round it would
        // be answered, and the session would wait forever.
        let stored = self
            .edit_session(|stored| {
                stored.session.open_entries.retain(|open| open != entry);
                Ok(())
            })
            .await?;
        if stored.session.open_entries.is_empty() {
            let occasion = Occasion { by: Author::Carrier, at: now(), pos: asked.pos };
            self.edit_plan(|plan| {
                plan.answered(&occasion);
                Ok(())
            })
            .await?;
        }
        self.telling(async {
            let changed = self.transcript.change(entry, |kind| answer.fill(kind, by)).await?;
            let answered = changed.map_or(asked, |changed| changed.after);
            self.log.publish(Event::Entry(answered.clone()));
            Ok(answered)
        })
        .await
    }

    /// Refuse an answer that does not fit. The entry, when this very answer was
    /// given before.
    pub(crate) async fn check_answer(&self, entry: &str, answer: &Answer, by: &Person) -> Result<Option<Entry>> {
        let mut asked = self.transcript.entry(entry).await?;
        if answer.is_given(&asked.kind, by) {
            return Ok(Some(asked));
        }
        answer.fill(&mut asked.kind, by).map(|()| None)
    }
}
