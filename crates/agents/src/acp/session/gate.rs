//! What a task waits for before it can have a session: a slot, a machine.

use std::time::Duration;

use carrier_core::ports::Launched;
use carrier_core::{json, Error, Result};

use crate::acp::site::{Absence, Site};
use crate::concurrency::Slot;
use crate::model::{Runner, TaskStatus, WaitKind};
use crate::runtimes::{is_over, Assignment, Desk, LOOK_FOR_MACHINE};

/// The wait before `job` can have a session, noted on its record; `None` when
/// it has its slot and its machine.
pub(super) async fn gate(
    desk: &Desk,
    job: &Assignment,
    site: &dyn Site,
    machine: Option<&Runner>,
    slot: &mut Slot,
) -> Result<Option<Duration>> {
    let absence = if site.is_ready() { None } else { Some(site.absence().await?) };
    if absence == Some(Absence::HandedOver) {
        return Ok(Some(LOOK_FOR_MACHINE));
    }
    let record = desk.record(job).await?;
    if record.status == TaskStatus::Working && record.acp.is_some() {
        // Its agent is at work already, whatever the limit says.
        slot.retake().await?;
    } else if let Some(after) = desk.admit(job, slot).await? {
        return Ok(Some(after));
    }
    let Some((absence, machine)) = absence.zip(machine) else {
        desk.waited(job).await?;
        return Ok(None);
    };
    let name = machine.title();
    let mut shown = json!({ "runner_id": machine.id, "runner_name": name });
    let Absence::Offline(patience) = absence else {
        let why = "connected to another carrier replica";
        shown["reason"] = why.into();
        let line = format!(
            "machine '{name}' is {why}; waiting until it connects to this one (run one carrier replica for agents on \
             machines)"
        );
        desk.wait(job, WaitKind::Elsewhere, &line, shown).await?;
        return Ok(Some(LOOK_FOR_MACHINE));
    };
    let line = format!("waiting for machine '{name}' to come online");
    if is_over(desk.wait(job, WaitKind::Machine, &line, shown).await?, patience) {
        let (step, id, seconds) = (&job.task.step_id, &machine.id, patience.as_secs());
        return Err(Error::Unavailable(format!(
            "[step '{step}'] machine '{name}' is offline: runner {id} did not come online within {seconds}s"
        )));
    }
    Ok(Some(LOOK_FOR_MACHINE))
}

/// The attempt is over without a result.
pub(super) async fn give_back(desk: &Desk, job: &Assignment, error: &Error) -> Result<()> {
    desk.waited(job).await?;
    let limited = matches!(error, Error::Exhausted(_));
    desk.update(job, |record| {
        record.acp = None;
        record.status = if limited { TaskStatus::Limited } else { TaskStatus::Failed };
    })
    .await
}

/// See whether `job` can go on; [`run`] does, when this has nothing to say.
pub(crate) async fn look(desk: &Desk, job: &Assignment, site: &dyn Site) -> Result<Option<Launched>> {
    if desk.record(job).await?.status != TaskStatus::Working {
        return Ok(None);
    }
    let machine = site.machine().await?;
    let mut slot = desk.slot(job, machine.as_ref()).await?;
    let gate = gate(desk, job, site, machine.as_ref(), &mut slot).await;
    job.notes.flush().await;
    if let Err(error) = &gate {
        give_back(desk, job, error).await?;
        slot.release().await;
    }
    Ok(gate?.map(|after| Launched::Again { after }))
}
