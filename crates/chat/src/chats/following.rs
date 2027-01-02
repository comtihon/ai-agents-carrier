//! Every session with work is followed by one process.

use std::future::Future;

use tokio::task::{Id, JoinSet};

use super::*;
use crate::follower::Follower;
use crate::lease::{self, Lease};

impl Chats {
    /// Follow every session that has work and that no other process follows,
    /// until `stop`. The agents go on working then, for whoever is next.
    pub async fn run(self: Arc<Self>, stop: impl Future<Output = ()> + Send) {
        let mut followers = JoinSet::new();
        let mut followed: HashMap<Id, String> = HashMap::new();
        tokio::pin!(stop);
        loop {
            match self.unfollowed(&followed).await {
                Ok(sessions) => {
                    for id in sessions {
                        let task = followers.spawn(Arc::clone(&self).follow(id.clone()));
                        followed.insert(task.id(), id);
                    }
                }
                Err(error) => tracing::warn!(%error, "could not look for chat sessions with work"),
            }
            let again = tokio::time::sleep(self.take_up_every);
            tokio::pin!(again);
            loop {
                tokio::select! {
                    () = &mut stop => {
                        followers.shutdown().await;
                        return self.let_go(followed.into_values()).await;
                    }
                    () = self.work.notified() => break,
                    () = &mut again => break,
                    Some(ended) = followers.join_next_with_id() => {
                        let task = match ended {
                            Ok((task, ())) => task,
                            Err(error) => {
                                tracing::error!(%error, "a follower of a chat session broke");
                                error.id()
                            }
                        };
                        followed.remove(&task);
                    }
                }
            }
        }
    }

    async fn unfollowed(&self, followed: &HashMap<Id, String>) -> Result<Vec<String>> {
        let with_work = self.stores.sessions.find(Object::from_iter([("has_work".to_owned(), true.into())])).await?;
        let served = with_work.into_iter().filter(|stored| self.rules.backend.is_on(stored.session.agent.as_ref()));
        let ids = served.map(|stored| stored.session.id);
        Ok(ids.filter(|id| !followed.values().any(|known| known == id)).collect())
    }

    async fn follow(self: Arc<Self>, id: String) {
        let lease = match Lease::take(&self.leases, &id, &self.holder).await {
            Ok(Some(lease)) => lease,
            Ok(None) => return,
            Err(error) => return tracing::warn!(session = id, %error, "could not claim a chat session"),
        };
        let open = match self.open(&id).await {
            Ok(open) => open,
            Err(error) => {
                tracing::warn!(session = id, %error, "could not take up a chat session");
                return lease.release().await;
            }
        };
        let _mark = Followed::mark(&open);
        Follower::new(Arc::clone(&open), self.rules.clone(), lease).run().await;
    }

    /// The next process need not wait until the leases expire.
    async fn let_go(&self, sessions: impl Iterator<Item = String>) {
        for id in sessions {
            if let Err(error) = self.leases.release(&lease::key(&id), &self.holder).await {
                tracing::warn!(session = id, %error, "could not release a chat session; it expires");
            }
        }
    }
}

/// Says that the session is followed here, however the follower ends.
struct Followed<'a>(&'a OpenChat);

impl<'a> Followed<'a> {
    fn mark(open: &'a OpenChat) -> Self {
        open.is_followed.store(true, Ordering::SeqCst);
        Self(open)
    }
}

impl Drop for Followed<'_> {
    fn drop(&mut self) {
        self.0.is_followed.store(false, Ordering::SeqCst);
    }
}
