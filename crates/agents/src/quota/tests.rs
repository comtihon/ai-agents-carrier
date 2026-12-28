use std::collections::BTreeMap;
use std::sync::Mutex;

use carrier_store::memory::MemoryStore;
use chrono::TimeDelta;

use super::*;
use crate::limits::LimitPolicy;

struct Pools(bool);

#[async_trait]
impl Capacity for Pools {
    async fn has_capacity(&self, key: &str) -> Result<bool> {
        Ok(self.0 && key.starts_with("pool:"))
    }
}

/// Runs by id: whether each waits. `broken` ones cannot be resumed.
#[derive(Default)]
struct Runs {
    status: Mutex<BTreeMap<String, RunStatus>>,
    broken: Mutex<Vec<String>>,
    resumed: Mutex<Vec<String>>,
}

#[async_trait]
impl RunResumer for Runs {
    async fn resume(&self, run: &str, _: Option<&str>, value: Resume) -> Result<()> {
        assert_eq!(value, Resume::QuotaAvailable);
        if self.broken.lock().unwrap().iter().any(|b| b == run) {
            return Err(Error::Unavailable("down".into()));
        }
        let mut status = self.status.lock().unwrap();
        match status.get(run) {
            Some(RunStatus::WaitingQuota) => {
                status.insert(run.into(), RunStatus::Running);
                self.resumed.lock().unwrap().push(run.into());
                Ok(())
            }
            Some(_) => Err(Error::Conflict("not waiting".into())),
            None => Err(Error::not_found("run", run)),
        }
    }
    async fn status(&self, run: &str) -> Result<Option<RunStatus>> {
        Ok(self.status.lock().unwrap().get(run).copied())
    }
}

struct World {
    queue: QuotaQueue,
    release: QuotaRelease,
    runs: Arc<Runs>,
}

const KEY: &str = "agent:a";

impl World {
    fn new() -> Self {
        let locks = Arc::new(MemoryStore::new().repository::<QuotaLock>());
        let queue = QuotaQueue::new(locks, Arc::new(Pools(true)));
        let runs = Arc::new(Runs::default());
        Self { release: QuotaRelease::new(queue.clone(), runs.clone()), queue, runs }
    }

    fn set(&self, run: &str, status: RunStatus) {
        self.runs.status.lock().unwrap().insert(run.into(), status);
    }

    async fn hit(&self, run: &str, since: i64, resets_in: Option<i64>) {
        let now = Utc::now();
        let policy = LimitPolicy { margin_s: 0, retry_s: 0, ..LimitPolicy::default() };
        let reset = resets_in.map(|s| (now + TimeDelta::seconds(s), crate::limits::ResetSource::Unix));
        let limit = UsageLimit::new(LimitKind::UsageLimit, "limit reached", reset, now, &policy);
        let verdict = self.queue.hit(claim(run, since, false), &limit).await.unwrap();
        assert!(matches!(verdict, Admission::Wait(_)));
        self.set(run, RunStatus::WaitingQuota);
    }

    async fn tick(&self) -> Vec<String> {
        self.release.run(Object::new()).await.unwrap();
        std::mem::take(&mut *self.runs.resumed.lock().unwrap())
    }

    async fn lock(&self) -> Option<QuotaLock> {
        self.queue.list().await.unwrap().pop()
    }
}

fn claim(run_id: &str, since: i64, fail_on_quota: bool) -> Claim<'_> {
    let since = Some(DateTime::from_timestamp(since, 0).unwrap());
    Claim { key: KEY, run_id, step_id: "s", since, fail_on_quota }
}

#[tokio::test]
async fn with_fail_on_quota_the_step_fails_and_the_runtime_is_locked() {
    let w = World::new();
    assert_eq!(w.queue.admit(claim("r", 0, true)).await.unwrap(), Admission::Proceed);
    let limit = UsageLimit::new(LimitKind::UsageLimit, "limit reached", None, Utc::now(), &LimitPolicy::default());
    let Admission::Refused(why) = w.queue.hit(claim("r", 0, true), &limit).await.unwrap() else { panic!() };
    assert!(
        why.contains("runtime 'agent:a' is out of quota (limit reached); the workflow has fail_on_quota on"),
        "{why}"
    );
    let Admission::Refused(why) = w.queue.admit(claim("r2", 0, true)).await.unwrap() else { panic!() };
    assert!(why.contains("[step 's'] runtime 'agent:a' is out of quota (limit reached) until"), "{why}");
    assert!(w.lock().await.unwrap().queue.is_empty());
}

#[tokio::test]
async fn nobody_is_resumed_before_the_reset() {
    let w = World::new();
    w.hit("a", 1, Some(3600)).await;
    w.set("b", RunStatus::WaitingQuota);
    let Admission::Wait(pause) = w.queue.admit(claim("b", 2, false)).await.unwrap() else { panic!() };
    assert_eq!((pause.key.as_deref(), pause.message.as_str()), (Some(KEY), "limit reached"));
    assert_eq!(pause.since.timestamp(), 2);
    assert!(w.tick().await.is_empty());
    assert_eq!(w.lock().await.unwrap().queue.len(), 2);
}

#[tokio::test]
async fn at_the_reset_everyone_is_resumed_in_the_order_they_first_waited() {
    let w = World::new();
    for (run, since) in [("c", 3), ("a", 1), ("b", 2)] {
        w.hit(run, since, Some(0)).await;
    }
    assert_eq!(w.tick().await, ["a", "b", "c"]);
    assert!(w.lock().await.is_none());
}

#[tokio::test]
async fn without_a_reset_time_one_run_probes_first() {
    let w = World::new();
    for (run, since) in [("a", 1), ("b", 2), ("c", 3)] {
        w.hit(run, since, None).await;
    }
    assert_eq!(w.tick().await, ["a"]);
    assert_eq!(w.queue.admit(claim("a", 1, false)).await.unwrap(), Admission::Proceed);
    assert!(w.tick().await.is_empty(), "the probe is still running");
    w.queue.done(KEY, "a", "s", true).await.unwrap();
    assert_eq!(w.tick().await, ["b", "c"]);
}

#[tokio::test]
async fn a_probe_that_fails_for_another_reason_proves_nothing() {
    let w = World::new();
    for (run, since) in [("a", 1), ("b", 2), ("c", 3)] {
        w.hit(run, since, None).await;
    }
    w.tick().await;
    w.queue.done(KEY, "a", "s", false).await.unwrap();
    assert_eq!(w.tick().await, ["b"]);
}

#[tokio::test]
async fn a_resumed_run_out_of_quota_again_keeps_its_place() {
    let w = World::new();
    w.hit("a", 1, None).await;
    w.hit("b", 2, None).await;
    assert_eq!(w.tick().await, ["a"]);
    w.hit("a", 99, None).await;
    let lock = w.lock().await.unwrap();
    assert_eq!(lock.queue.iter().map(|e| e.run_id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!((lock.probes, lock.active), (1, None));
}

#[tokio::test]
async fn credits_added_resume_the_queue_at_once() {
    let w = World::new();
    w.hit("a", 1, Some(3600)).await;
    w.hit("b", 2, Some(3600)).await;
    assert!(w.release.resume_now(KEY).await.unwrap());
    assert_eq!(*w.runs.resumed.lock().unwrap(), ["a", "b"]);
    assert!(!w.release.resume_now("agent:other").await.unwrap());
}

#[tokio::test]
async fn finished_runs_leave_the_queue() {
    let w = World::new();
    w.hit("a", 1, None).await;
    w.hit("b", 2, None).await;
    w.set("a", RunStatus::Cancelled);
    assert_eq!(w.tick().await, ["b"]);
    // The probe ends without telling: the next pass notices.
    w.hit("c", 3, None).await;
    w.set("b", RunStatus::Failed);
    assert_eq!(w.tick().await, ["c"]);
}

#[tokio::test]
async fn a_run_that_cannot_be_resumed_keeps_its_place_and_finally_goes_last() {
    let w = World::new();
    w.hit("a", 1, None).await;
    w.hit("b", 2, None).await;
    w.runs.broken.lock().unwrap().push("a".into());
    w.runs.broken.lock().unwrap().push("b".into());
    for _ in 0..4 {
        assert!(w.tick().await.is_empty());
        assert_eq!(w.lock().await.unwrap().queue[0].run_id, "a");
    }
    w.tick().await;
    assert_eq!(w.lock().await.unwrap().queue.len(), 2);
    w.runs.broken.lock().unwrap().clear();
    assert_eq!(w.tick().await.len(), 1);
}

#[tokio::test]
async fn a_step_that_has_not_suspended_yet_is_not_lost() {
    let w = World::new();
    w.hit("a", 1, Some(0)).await;
    w.set("a", RunStatus::Running);
    assert!(w.tick().await.is_empty());
    w.set("a", RunStatus::WaitingQuota);
    assert_eq!(w.tick().await, ["a"]);
}

#[tokio::test]
async fn a_pool_with_a_member_in_quota_is_not_locked() {
    let w = World::new();
    let limit = UsageLimit::new(LimitKind::UsageLimit, "x", None, Utc::now(), &LimitPolicy::default());
    let pool = |run_id| Claim { key: "pool:p", run_id, step_id: "s", since: None, fail_on_quota: true };
    w.queue.hit(pool("a"), &limit).await.unwrap();
    assert_eq!(w.queue.admit(pool("b")).await.unwrap(), Admission::Proceed);
}

#[tokio::test]
async fn a_runtime_nobody_waits_for_is_as_if_never_locked() {
    let w = World::new();
    w.hit("a", 1, Some(-5)).await;
    assert_eq!(w.tick().await, ["a"]);
    w.queue.done(KEY, "a", "s", true).await.unwrap();
    assert!(w.queue.list().await.unwrap().is_empty());
    assert!(!w.queue.unlock(KEY).await.unwrap());
    let left = w.queue.locks.get(KEY).await.unwrap().unwrap();
    assert_eq!((left.confirmed, left.probes, left.message.as_str()), (false, 0, ""));
    // A run that reads the lock now and queues then is not lost with it.
    w.hit("b", 2, Some(-5)).await;
    assert_eq!(w.tick().await, ["b"]);
}
