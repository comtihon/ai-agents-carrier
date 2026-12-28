//! Choices of a setup, such as when a scheduled workflow runs.
//!
//! An option that says what it `sets` is a field of a step of a shipped
//! workflow. The workflow is the only place where it is stored, so the wizard
//! and the editor of workflows cannot disagree. Any other answer is remembered,
//! or applying a setup again would do without it.

use carrier_core::model::WorkflowDefinition;
use carrier_core::step::Step;
use carrier_core::{Error, Object, Result, Value};
use carrier_steps::triggers::{check_schedule, check_time_zone};
use serde::{Deserialize, Serialize};

use super::known_target;
use crate::packs::Pack;

/// What an option takes, and how a form asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionKind {
    Text,
    /// A cron expression with five fields.
    Schedule,
    /// An IANA name.
    TimeZone,
    /// One of `choices`.
    Choice,
    /// A list of targets.
    Targets,
    /// By target, an object with some of `fields`.
    TargetSettings,
}

/// A field of a step.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    /// `default_key` of a workflow of the pack.
    pub workflow: String,
    pub step: String,
    pub field: String,
}

impl Place {
    fn is_at(&self, step: &Step) -> bool {
        step.id == self.step
    }

    /// `None`: the step is gone.
    pub(super) fn read(&self, steps: &[Step]) -> Option<Value> {
        let step = steps.iter().find(|step| self.is_at(step))?;
        Some(step.config.get(&self.field).cloned().unwrap_or(Value::Null))
    }

    /// Whether that changed anything.
    pub(super) fn write(&self, workflow: &mut WorkflowDefinition, value: &Value) -> bool {
        let Some(step) = workflow.steps.iter_mut().find(|step| self.is_at(step)) else { return false };
        step.config.insert(self.field.clone(), value.clone()).as_ref() != Some(value)
    }
}

/// One thing somebody may answer or change.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetupOption {
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "type")]
    pub kind: OptionKind,
    /// For [`OptionKind::Choice`]. The first one is the default of an option
    /// that sets nothing.
    #[serde(default)]
    pub choices: Vec<Choice>,
    /// For [`OptionKind::TargetSettings`].
    #[serde(default)]
    pub fields: Vec<SettingField>,
    /// Without one the answer is only for the prerequisites. The one a setup was
    /// applied with last is remembered.
    #[serde(default, skip_serializing)]
    pub sets: Option<Place>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    pub value: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SettingField {
    pub key: String,
    pub name: String,
    /// Empty: any text.
    #[serde(default)]
    pub choices: Vec<Choice>,
}

fn is_choice(choices: &[Choice], value: &str) -> bool {
    choices.iter().any(|choice| choice.value == value)
}

fn listed(choices: &[Choice]) -> String {
    choices.iter().map(|choice| choice.value.as_str()).collect::<Vec<_>>().join(", ")
}

impl SetupOption {
    fn refuse(&self, why: impl std::fmt::Display) -> Error {
        Error::Invalid(format!("\"{}\": {why}", self.name))
    }

    /// `value` as it is stored, with targets in the spelling of `targets`.
    pub(super) fn checked(&self, value: &Value, targets: &[String]) -> Result<Value> {
        let text = || value.as_str().map(str::trim).ok_or_else(|| self.refuse("it is a text"));
        let target = |name: &str| known_target(name, targets).map_err(|e| self.refuse(e));
        match self.kind {
            OptionKind::Text => text().map(Value::from),
            OptionKind::Schedule => {
                check_schedule(text()?).map_err(|e| self.refuse(e))?;
                text().map(Value::from)
            }
            OptionKind::TimeZone => {
                check_time_zone(text()?).map_err(|e| self.refuse(e))?;
                text().map(Value::from)
            }
            OptionKind::Choice if is_choice(&self.choices, text()?) => text().map(Value::from),
            OptionKind::Choice => Err(self.refuse(format!("use {}", listed(&self.choices)))),
            OptionKind::Targets => {
                let names: Vec<String> =
                    serde_json::from_value(value.clone()).map_err(|_| self.refuse("it is a list of targets"))?;
                let mut found = Vec::new();
                for name in names.iter().filter(|name| !name.trim().is_empty()) {
                    let name = Value::from(target(name)?);
                    if !found.contains(&name) {
                        found.push(name);
                    }
                }
                Ok(found.into())
            }
            OptionKind::TargetSettings => {
                let settings = value.as_object().ok_or_else(|| self.refuse("it is an object by target"))?;
                let mut found = Object::new();
                for (name, fields) in settings {
                    let fields = self.fields_of(name, fields)?;
                    if !fields.is_empty() {
                        found.insert(target(name)?, fields.into());
                    }
                }
                Ok(found.into())
            }
        }
    }

    /// The settings of one target, without empty ones.
    fn fields_of(&self, target: &str, given: &Value) -> Result<Object> {
        let refuse = |why: String| self.refuse(format!("{target}: {why}"));
        let given = given.as_object().ok_or_else(|| refuse("it is an object".into()))?;
        let mut found = Object::new();
        for (key, value) in given {
            let field = self.fields.iter().find(|field| field.key == *key);
            let field = field.ok_or_else(|| refuse(format!("unknown setting '{key}'")))?;
            let text = match value {
                Value::Null => continue,
                Value::String(text) => text.trim(),
                _ => return Err(refuse(format!("\"{}\" is a text", field.name))),
            };
            if text.is_empty() {
                continue;
            }
            if !field.choices.is_empty() && !is_choice(&field.choices, text) {
                return Err(refuse(format!("\"{}\" is one of {}", field.name, listed(&field.choices))));
            }
            found.insert(key.clone(), text.into());
        }
        Ok(found)
    }

    /// What the pack has; for an option that sets nothing its first choice.
    pub(super) fn default_in(&self, pack: &Pack) -> Option<Value> {
        let Some(place) = &self.sets else {
            return self.choices.first().map(|choice| choice.value.as_str().into());
        };
        place.read(&pack.workflow(&place.workflow)?.definition.steps)
    }

    /// Refuses an option that sets nothing, or has a default it would refuse.
    pub(super) fn check(&self, pack: &Pack) -> Result<()> {
        if self.kind == OptionKind::Choice && self.choices.is_empty() {
            return Err(self.refuse("it has no choices"));
        }
        if self.sets.is_none() {
            return Ok(());
        }
        let default = self.default_in(pack).filter(|value| !value.is_null());
        let default = default.ok_or_else(|| self.refuse("it sets a field that no step of the pack has"))?;
        self.checked(&default, &[]).map(drop)
    }
}

/// An option and how it stands.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OptionView {
    #[serde(flatten)]
    pub option: SetupOption,
    /// What the setup installs unless something else is chosen.
    pub default: Value,
    /// What the installed workflow has or was answered last, else the default.
    /// `null`: there is none of them, or somebody removed the step.
    pub value: Value,
}
