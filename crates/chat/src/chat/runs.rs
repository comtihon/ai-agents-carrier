//! Runs of the session: noted before they start, followed until they end.

use carrier_core::model::RunStatus;

use super::turns::call_off_question;
use super::*;
use crate::run::{RunAsk, RunReport, SessionRun};
use crate::session::Queued;

/// Runs a session remembers. The oldest that ended go first.
const MAX_RUNS: usize = 50;

impl Chat {
    pub(crate) async fn add_run(&self, run_id: &str, title: &str, most: usize) -> Result<()> {
        let _writing = self.writing.lock().await;
        self.edit_session(|stored| {
            if stored.is_closed() {
                return Err(Error::Conflict("this session is closed".into()));
            }
            let running = stored.runs.iter().filter(|run| !run.is_over).count();
            if running >= most {
                return Err(Error::Conflict(format!("{running} works of this chat go on already, and {most} may")));
            }
            stored.runs.push(SessionRun {
                run_id: run_id.to_owned(),
                title: title.to_owned(),
                status: RunStatus::Running,
                at: now(),
                mark: String::new(),
                is_over: false,
                is_stopped: false,
                asks: Vec::new(),
            });
            if let Some(oldest) =
                stored.runs.iter().position(|run| run.is_over).filter(|_| stored.runs.len() > MAX_RUNS)
            {
                stored.runs.remove(oldest);
            }
            Ok(())
        })
        .await
        .map(drop)
    }

    pub(crate) async fn forget_run(&self, run_id: &str) -> Result<()> {
        let _writing = self.writing.lock().await;
        let forget = |stored: &mut StoredSession| {
            stored.runs.retain(|run| run.run_id != run_id);
            Ok(())
        };
        self.edit_session(forget).await.map(drop)
    }

    pub(crate) async fn stops_run(&self, run_id: &str, is_stopped: bool) -> Result<()> {
        let _writing = self.writing.lock().await;
        let mark = |stored: &mut StoredSession| {
            stored.runs.iter_mut().filter(|run| run.run_id == run_id).for_each(|run| run.is_stopped = is_stopped);
            Ok(())
        };
        self.edit_session(mark).await.map(drop)
    }

    /// Take over what became of a run. Like a turn this can be repeated after
    /// the process died in it: the session, written last, makes it count.
    pub(crate) async fn follow_run(&self, run_id: &str, report: &RunReport) -> Result<()> {
        let _writing = self.writing.lock().await;
        let stored = self.stored().await?;
        let Some(run) = stored.runs.iter().find(|run| run.run_id == run_id && !run.is_over) else { return Ok(()) };
        let hint = stored.last_page;
        let occasion = Occasion { by: Author::Carrier, at: now(), pos: self.transcript.last_pos(hint).await? };
        let mut has_room = true;
        let plan = self
            .edit_plan(|plan| {
                has_room = plan.follow(run, report, &occasion);
                Ok(())
            })
            .await?;
        if !has_room {
            tracing::warn!(session = self.id, run = run_id, "the plan of a chat is full; it does not show a run");
        }
        let its_item = plan.items.iter().find(|item| item.run_id.as_deref() == Some(run_id) && item.job_id.is_none());
        let its_item = its_item.map(|item| item.id.clone());

        let is_open = |ask: &RunAsk| report.asks.iter().any(|new| new.request == ask.request);
        for ask in run.asks.iter().filter(|ask| !is_open(ask)) {
            let given = report.answers.iter().find(|given| given.entry == ask.entry);
            let settle = |kind: &mut EntryKind| match given {
                // It may have been answered here.
                Some(given) if kind.open_question().is_some() => given.answer.fill(kind, &given.by).or_else(|error| {
                    // It would not fit the next time either, and the run goes on.
                    tracing::warn!(session = self.id, run = run_id, %error, "an answer to a run is not shown");
                    call_off_question(kind)
                }),
                Some(_) => Ok(()),
                None => call_off_question(kind),
            };
            self.change(&ask.entry, settle).await?;
        }
        let mut inserted = Vec::new();
        let mut asks: Vec<RunAsk> = run.asks.iter().filter(|ask| is_open(ask)).cloned().collect();
        for new in report.asks.iter().filter(|_| !stored.is_closed()) {
            if asks.iter().any(|ask| ask.request == new.request) {
                continue;
            }
            let op = OpId::parse(&format!("{run_id}-{}", new.request))?;
            let entry = self.insert_for(hint, &op, new.kind.clone(), its_item.clone()).await?;
            asks.push(RunAsk { entry: entry.id.clone(), request: new.request.clone(), about: new.about.clone() });
            inserted.push(entry);
        }
        let is_told = !stored.is_closed() && !(run.is_stopped && report.status != RunStatus::Completed);
        let mut told = None;
        if let Some((level, text)) = report.end.clone().filter(|_| !stored.is_closed()) {
            let op = OpId::parse(&format!("{run_id}-end"))?;
            let entry = self.insert_for(hint, &op, EntryKind::Notice { level, text }, its_item).await?;
            told = is_told.then(|| Queued { entry: entry.id.clone(), at: entry.at, run: Some(run_id.to_owned()) });
            inserted.push(entry);
        }
        self.settle(&inserted, None, |_, stored| {
            let is_closed = stored.is_closed();
            let Some(run) = stored.runs.iter_mut().find(|run| run.run_id == run_id && !run.is_over) else { return };
            let gone = run.asks.iter().filter(|ask| !is_open(ask)).map(|ask| &ask.entry);
            stored.session.open_entries.retain(|open| gone.clone().all(|gone| gone != open));
            run.asks.clone_from(&asks);
            (run.status, run.is_over) = (report.status, report.end.is_some());
            run.mark.clone_from(&report.mark);
            // Together with `is_over`, so it is told once.
            let Some(told) = told.clone().filter(|_| !is_closed) else { return };
            if stored.session.state == SessionState::OutOfQuota {
                // What waits is a message, and there may be room for a result.
                stored.session.state = SessionState::Idle;
                stored.work.queue.insert(0, told);
            } else {
                stored.work.queue.push(told);
            }
        })
        .await
    }

    /// Refuse an answer that does not fit. The entry, when this very answer was
    /// given before.
    pub(crate) async fn check_answer(&self, entry: &str, answer: &Answer, by: &str) -> Result<Option<Entry>> {
        let mut asked = self.transcript.entry(entry).await?;
        if answer.is_given(&asked.kind, by) {
            return Ok(Some(asked));
        }
        answer.fill(&mut asked.kind, by).map(|()| None)
    }

    pub(crate) async fn entry(&self, entry: &str) -> Result<Entry> {
        self.transcript.entry(entry).await
    }

    async fn insert_for(&self, hint: u64, op: &OpId, kind: EntryKind, plan_item: Option<String>) -> Result<Entry> {
        self.telling(async {
            let origin = Origin::Operation(&Author::Carrier, op);
            let entry = self.transcript.insert(hint, origin, kind, plan_item).await?;
            self.log.publish(Event::Entry(entry.clone()));
            Ok(entry)
        })
        .await
    }
}
