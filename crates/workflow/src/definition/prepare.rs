use std::sync::Arc;

use carrier_core::model::{Caller, Permission, WorkflowDefinition};
use carrier_core::ports::{InlineScript, Repository, ScriptCapture};
use carrier_core::step::{BuildContext, Step};
use carrier_core::{Error, Result, Value};
use serde::Serialize;

use super::moved;
use super::normalize::{check_ids, normalize_edges};
use crate::compile::Compiler;
use crate::on_finish;
use crate::scheduler::Schedule;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The workflow cannot be started.
    Error,
    /// It can, but does something else than under the version that stored it.
    Notice,
}

/// What somebody should know about a stored workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub severity: Severity,
    pub workflow_id: String,
    /// `None` when it concerns the workflow as a whole.
    pub step_id: Option<String>,
    pub message: String,
}

/// Makes a definition ready to be stored. Every path that stores one (REST,
/// tools, definition repositories, packs) goes through here.
#[derive(Clone)]
pub struct Definitions {
    compiler: Compiler,
    scripts: Option<Arc<dyn ScriptCapture>>,
}

impl Definitions {
    pub fn new(compiler: Compiler, scripts: Option<Arc<dyn ScriptCapture>>) -> Self {
        Self { compiler, scripts }
    }

    /// Check `workflow`, write out its implicit edges and move inline scripts
    /// to the library. Nothing is stored unless every check passed.
    pub async fn prepare(&self, caller: &Caller, workflow: &mut WorkflowDefinition) -> Result<()> {
        check_ids(&workflow.id, &mut workflow.steps)?;
        self.check_admin_steps(caller, workflow)?;
        self.compiler.compile(workflow)?;
        on_finish::validate(self.compiler.registry(), workflow)?;
        on_finish::build(&self.compiler, workflow)?;
        self.check_references(workflow).await?;
        self.capture_scripts(workflow).await;
        normalize_edges(&mut workflow.steps);
        Ok(())
    }

    /// Everything that keeps stored workflows from being started, switched off
    /// ones included, and what will behave differently. Run it before pointing
    /// this version at a database carrier 1.x wrote: conditions and settings
    /// are checked more strictly, and `cron` counts days in the standard way.
    pub async fn check_stored(&self, workflows: &dyn Repository<WorkflowDefinition>) -> Result<Vec<Problem>> {
        let mut problems = Vec::new();
        for workflow in workflows.list().await? {
            problems.extend(self.problems(&workflow).await);
            // A schedule that is wrong is among the problems already.
            for schedule in workflow.steps.iter().filter_map(|step| Schedule::of(&workflow.id, step).ok()?) {
                let days = schedule.config.moved_days().into_iter();
                problems.extend(days.map(|message| notice(&workflow, &schedule.step_id, message)));
            }
            let steps = workflow.steps.iter();
            let moved = steps.filter_map(|step| self.compiler.registry().get(&step.kind)?.moved_output(step));
            for output in moved {
                let readers = moved::readers(&workflow, &output).into_iter();
                problems.extend(readers.map(|(step, message)| notice(&workflow, step, message)));
            }
        }
        Ok(problems)
    }

    /// Everything that keeps one definition from being started, not only the
    /// first problem.
    pub async fn problems(&self, workflow: &WorkflowDefinition) -> Vec<Problem> {
        let mut found: Vec<(Option<String>, Error)> = Vec::new();
        found.extend(check_ids(&workflow.id, &mut workflow.steps.clone()).err().map(|e| (None, e)));
        let of_steps = self.compiler.step_problems(workflow).into_iter();
        found.extend(of_steps.chain(on_finish::step_problems(&self.compiler, workflow)).map(|(id, e)| (Some(id), e)));
        found.extend(on_finish::validate(self.compiler.registry(), workflow).err().map(|e| (None, e)));
        if found.is_empty() {
            found.extend(self.compiler.compile(workflow).err().map(|e| (None, e)));
        }
        let ctx = BuildContext { workflow };
        for step in workflow.steps.iter().chain(&workflow.on_finish) {
            let Some(step_type) = self.compiler.registry().get(&step.kind) else { continue };
            match step_type.check_references(step, &ctx).await {
                Ok(missing) => found.extend(missing.into_iter().map(|m| (Some(step.id.clone()), Error::Invalid(m)))),
                Err(error) => found.push((Some(step.id.clone()), error)),
            }
        }
        let mut problems: Vec<Problem> = Vec::new();
        for (step_id, error) in found {
            let (severity, workflow_id) = (Severity::Error, workflow.id.clone());
            let problem = Problem { severity, workflow_id, step_id, message: error.to_string() };
            if !problems.iter().any(|p| p.message == problem.message && p.step_id == problem.step_id) {
                problems.push(problem);
            }
        }
        problems
    }

    fn check_admin_steps(&self, caller: &Caller, workflow: &WorkflowDefinition) -> Result<()> {
        if caller.has(Permission::Admin) {
            return Ok(());
        }
        let steps = workflow.steps.iter().chain(&workflow.on_finish);
        let mut reasons = steps.filter_map(|step| self.compiler.registry().get(&step.kind)?.admin_only(step));
        reasons.next().map_or(Ok(()), |reason| Err(Error::Forbidden(reason)))
    }

    async fn check_references(&self, workflow: &WorkflowDefinition) -> Result<()> {
        let ctx = BuildContext { workflow };
        let mut problems = Vec::new();
        for step in workflow.steps.iter().chain(&workflow.on_finish) {
            let step_type = self.compiler.registry().resolve(&workflow.id, step)?;
            problems.extend(step_type.check_references(step, &ctx).await?);
        }
        if problems.is_empty() {
            return Ok(());
        }
        Err(Error::Invalid(problems.join("; ")))
    }

    /// Best effort: the step still runs from its own code when the library
    /// cannot be written.
    async fn capture_scripts(&self, workflow: &mut WorkflowDefinition) {
        let Some(library) = &self.scripts else { return };
        for step in &mut workflow.steps {
            let step_type = self.compiler.registry().get(&step.kind);
            let Some(code) = step_type.and_then(|t| t.inline_script(step)) else { continue };
            if code.trim().is_empty() || text(step, "script_id").is_some() {
                continue;
            }
            let key = format!("{}-{}", workflow.id, step.id);
            let name = text(step, "name").unwrap_or(&step.id);
            let captured = format!("Captured from step '{}' of workflow '{}'", step.id, workflow.id);
            let description = text(step, "description").unwrap_or(&captured);
            let script = InlineScript { key: &key, name, description, code: &code, owner: &workflow.ownership };
            match library.capture(script).await {
                Ok(id) => {
                    step.config.insert("script_id".into(), id.into());
                }
                Err(error) => {
                    tracing::warn!(workflow = %workflow.id, step = %step.id, %error, "could not store the inline script");
                }
            }
        }
    }
}

fn notice(workflow: &WorkflowDefinition, step_id: &str, message: String) -> Problem {
    let (severity, workflow_id) = (Severity::Notice, workflow.id.clone());
    Problem { severity, workflow_id, step_id: Some(step_id.to_owned()), message }
}

fn text<'a>(step: &'a Step, field: &str) -> Option<&'a str> {
    step.config.get(field).and_then(Value::as_str).filter(|t| !t.is_empty())
}
