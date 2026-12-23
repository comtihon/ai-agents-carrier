use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub(crate) struct Delivery {
    pub(crate) node: String,
    pub(crate) value: Value,
    pub(crate) ack: oneshot::Sender<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ResumeError {
    /// The execution ended before taking the value: use [`crate::Command::Resume`].
    #[error("the run is not executing here")]
    NotExecuting,
    #[error("the step is not waiting")]
    NotWaiting,
}

/// Reaches an execution in progress. Cheap to clone.
#[derive(Clone)]
pub struct RunHandle {
    deliveries: mpsc::UnboundedSender<Delivery>,
    stop: CancellationToken,
}

impl RunHandle {
    /// Resume one branch while others still run. Returns once committed. A
    /// value that arrives just before its step suspends is held until it does.
    pub async fn resume(&self, node: impl Into<String>, value: Value) -> Result<(), ResumeError> {
        let (ack, mut acked) = oneshot::channel();
        self.deliveries
            .send(Delivery { node: node.into(), value, ack })
            .map_err(|_| ResumeError::NotExecuting)?;
        // A value sent while the execution drops its inbox can stay in the
        // channel, its `ack` alive, for as long as this handle exists. So watch
        // the channel as well; every ack is sent before it closes.
        let answer = tokio::select! {
            biased;
            answer = &mut acked => answer.ok(),
            () = self.deliveries.closed() => acked.try_recv().ok(),
        };
        match answer {
            Some(true) => Ok(()),
            Some(false) => Err(ResumeError::NotWaiting),
            None => Err(ResumeError::NotExecuting),
        }
    }

    /// Abort the running steps and return [`crate::Progress::Stopped`].
    pub fn stop(&self) {
        self.stop.cancel();
    }
}

/// The engine's end of a [`RunHandle`].
pub struct Inbox {
    pub(crate) deliveries: mpsc::UnboundedReceiver<Delivery>,
    pub(crate) stop: CancellationToken,
}

/// A connected pair: pass the [`Inbox`] to [`crate::Engine::execute`].
pub fn control() -> (RunHandle, Inbox) {
    let (tx, rx) = mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    (RunHandle { deliveries: tx, stop: stop.clone() }, Inbox { deliveries: rx, stop })
}
