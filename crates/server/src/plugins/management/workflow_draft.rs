//! In the chat, changes of workflows go to a draft that the user publishes;
//! see [`crate::drafts`]. Other clients change the live workflow.

use carrier_core::model::WorkflowDefinition;
use carrier_core::{Object, Value};

use super::resolve::{self, search, Found};
use super::tool::{Ctx, Outcome, Surface};
use crate::drafts::{check_editable, Draft};

/// A workflow as the caller is about to change it.
pub struct Editable {
    /// With the changes of the draft.
    pub workflow: WorkflowDefinition,
    pub draft: Option<Draft>,
}

pub fn drafts_only(ctx: &Ctx) -> bool {
    ctx.surface == Surface::Chat
}

/// Like [`resolve::workflow`]; in the chat drafts are found as well.
pub async fn editable(ctx: &Ctx, query: &str) -> Outcome<Editable> {
    if !drafts_only(ctx) {
        return Ok(Editable { workflow: resolve::workflow(ctx, query).await?, draft: None });
    }
    let mut workflows = ctx.app.workflows.list(&ctx.caller).await?;
    let mut drafts = ctx.app.drafts.of(&ctx.caller).await?;
    drafts.retain(|draft| draft.is_new || workflows.iter().any(|workflow| workflow.id == draft.workflow_id));
    for draft in &drafts {
        match workflows.iter_mut().find(|workflow| workflow.id == draft.workflow_id) {
            Some(live) => *live = draft.applied(Some(live))?,
            None => workflows.push(draft.applied(None)?),
        }
    }
    match search(workflows, query, |w| (&w.id, &w.name)) {
        Found::One(workflow) => {
            let draft = drafts.into_iter().find(|draft| draft.workflow_id == workflow.id);
            Ok(Editable { workflow, draft })
        }
        // In the usual words.
        _ => resolve::workflow(ctx, query).await.map(|workflow| Editable { workflow, draft: None }),
    }
}

/// Put `body`, as the API takes it, into the draft. The text says what keeps
/// it from being published.
pub async fn save(ctx: &Ctx, id: &str, body: &Value) -> Outcome<String> {
    let live = ctx.app.workflows.find(&ctx.caller, id).await?;
    check_editable(&ctx.caller, live.as_ref())?;
    // What is null keeps its value.
    let given = body.as_object().into_iter().flatten();
    let given = given.filter(|(name, value)| !value.is_null() && *name != "id");
    let fields: Object = given.map(|(name, value)| (name.clone(), value.clone())).collect();
    let draft = ctx.app.drafts.save(&ctx.caller, id, &fields, live.as_ref(), None).await?;
    let problems = ctx.app.definitions.problems(&draft.applied(live.as_ref())?).await;
    if problems.is_empty() {
        return Ok(String::new());
    }
    let mut text = " It cannot be published before these problems are solved:".to_owned();
    for problem in problems {
        let step = problem.step_id.map(|id| format!("step '{id}': ")).unwrap_or_default();
        text.push_str(&format!("\n- {step}{}", problem.message));
    }
    Ok(text)
}
