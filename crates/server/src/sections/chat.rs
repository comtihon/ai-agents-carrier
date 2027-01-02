use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::model::{Runner, RuntimePool};
use carrier_auth::settings::{SectionCheck, SettingsSection};
use carrier_core::model::{AgentDefinition, Caller, Subject};
use carrier_core::ports::{LlmProvider, Repository};
use carrier_core::{Error, Result, Value};
use serde::{Deserialize, Serialize};

use super::LlmChoice;

/// What answers in the chat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Engine {
    /// A model of a configured provider; without one the deployment's default.
    Llm {
        #[serde(default)]
        provider: Option<String>,
        #[serde(default)]
        model: Option<String>,
    },
    /// An agent definition, where it says it runs.
    Agent { agent_id: String },
    /// An agent on a machine or on whichever of a pool is free.
    Runtime {
        #[serde(default)]
        runner_id: Option<String>,
        #[serde(default)]
        pool_id: Option<String>,
        /// Which one on the machine, as `codex`; left out: the machine's own.
        #[serde(default)]
        acp_agent: Option<String>,
        #[serde(default)]
        model: Option<String>,
    },
}

impl Default for Engine {
    fn default() -> Self {
        Self::Llm { provider: None, model: None }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    #[default]
    Day,
    Month,
}

/// The most that is used in one period. What is left out is not limited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Caps {
    pub period: Period,
    pub tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub messages: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamRules {
    pub team_id: String,
    #[serde(default)]
    pub engine: Option<Engine>,
    /// Groups and names of tools; `None`: all of them.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub caps: Option<Caps>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserRules {
    pub user_id: String,
    /// Instead of the team's; `None`: the team's.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// Besides the team's.
    #[serde(default)]
    pub caps: Option<Caps>,
}

/// US dollars per million tokens, for models whose API does not name a cost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub model: String,
    pub input: f64,
    /// Left out: as other input.
    #[serde(default)]
    pub cached_input: Option<f64>,
    pub output: f64,
}

/// What the assistant may have agents do in a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkRules {
    /// At the same time, in one session. 0: it starts none.
    pub max_running: u32,
    /// The plan waits until the user approved it.
    pub approve_plan: bool,
}

impl Default for WorkRules {
    fn default() -> Self {
        Self { max_running: 3, approve_plan: false }
    }
}

const MOST_RUNNING: u32 = 20;

/// The section `chat`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChatSettings {
    pub engine: Engine,
    pub teams: Vec<TeamRules>,
    pub users: Vec<UserRules>,
    pub prices: Vec<Price>,
    pub work: WorkRules,
}

impl ChatSettings {
    fn team(&self, person: Option<&Subject>) -> Option<&TeamRules> {
        let (team, _) = person?.team.as_ref()?;
        self.teams.iter().find(|rules| rules.team_id == *team)
    }

    fn user(&self, person: Option<&Subject>) -> Option<&UserRules> {
        let id = &person?.id;
        self.users.iter().find(|rules| rules.user_id == *id)
    }

    pub fn engine_for(&self, person: Option<&Subject>) -> &Engine {
        self.team(person).and_then(|rules| rules.engine.as_ref()).unwrap_or(&self.engine)
    }

    /// What the chat may use for them; `None`: everything they may use.
    pub fn tools_for(&self, person: Option<&Subject>) -> Option<&[String]> {
        let own = self.user(person).and_then(|rules| rules.tools.as_deref());
        own.or_else(|| self.team(person)?.tools.as_deref())
    }

    pub fn user_caps(&self, person: Option<&Subject>) -> Option<Caps> {
        self.user(person)?.caps
    }

    pub fn team_caps(&self, person: Option<&Subject>) -> Option<Caps> {
        self.team(person)?.caps
    }
}

fn unique<'a>(what: &str, ids: impl Iterator<Item = &'a String>) -> Result<()> {
    let mut seen = BTreeSet::new();
    for id in ids {
        if id.trim().is_empty() {
            return Err(Error::Invalid(format!("{what}: an id is empty")));
        }
        if !seen.insert(id) {
            return Err(Error::Invalid(format!("{what}: '{id}' is there twice")));
        }
    }
    Ok(())
}

impl SettingsSection for ChatSettings {
    const NAME: &'static str = "chat";

    fn check(&self) -> Result<()> {
        if self.work.max_running > MOST_RUNNING {
            return Err(Error::Invalid(format!("work.max_running: at most {MOST_RUNNING}")));
        }
        unique("teams", self.teams.iter().map(|rules| &rules.team_id))?;
        unique("users", self.users.iter().map(|rules| &rules.user_id))?;
        unique("prices", self.prices.iter().map(|price| &price.model))?;
        let positive = |number: f64| number.is_finite() && number >= 0.0;
        let caps = self.teams.iter().filter_map(|t| t.caps).chain(self.users.iter().filter_map(|u| u.caps));
        for caps in caps {
            if caps.tokens == Some(0)
                || caps.messages == Some(0)
                || caps.cost_usd.is_some_and(|c| c.is_nan() || c <= 0.0)
            {
                return Err(Error::Invalid("caps: a cap must be more than 0; leave it out for none".into()));
            }
        }
        let fine =
            |price: &Price| positive(price.input) && positive(price.output) && price.cached_input.is_none_or(positive);
        match self.prices.iter().find(|price| !fine(price)) {
            Some(price) => Err(Error::Invalid(format!("prices: '{}' has a price below 0", price.model))),
            None => Ok(()),
        }
    }
}

/// Refuses an engine that does not exist.
pub struct ChatCheck {
    pub llms: Arc<dyn LlmProvider>,
    pub agents: Arc<dyn Repository<AgentDefinition>>,
    pub runners: Arc<dyn Repository<Runner>>,
    pub pools: Arc<dyn Repository<RuntimePool>>,
}

impl ChatCheck {
    async fn engine(&self, engine: &Engine) -> Result<()> {
        let missing = |what: &str, id: &str| Err(Error::Invalid(format!("engine: there is no {what} '{id}'")));
        match engine {
            Engine::Llm { provider: Some(provider), model } => {
                LlmChoice { provider: provider.clone(), model: model.clone() }.check(&*self.llms)
            }
            Engine::Llm { .. } => Ok(()),
            Engine::Agent { agent_id } => match self.agents.get(agent_id).await? {
                Some(_) => Ok(()),
                None => missing("agent", agent_id),
            },
            Engine::Runtime { runner_id: Some(id), pool_id: None, .. } => match self.runners.get(id).await? {
                Some(_) => Ok(()),
                None => missing("machine", id),
            },
            Engine::Runtime { runner_id: None, pool_id: Some(id), .. } => match self.pools.get(id).await? {
                Some(_) => Ok(()),
                None => missing("pool", id),
            },
            Engine::Runtime { .. } => Err(Error::Invalid("engine: name either a runner_id or a pool_id".into())),
        }
    }
}

#[async_trait]
impl SectionCheck for ChatCheck {
    async fn check(&self, _: &Caller, value: &Value) -> Result<()> {
        let settings = ChatSettings::deserialize(value).map_err(Error::internal)?;
        self.engine(&settings.engine).await?;
        for engine in settings.teams.iter().filter_map(|rules| rules.engine.as_ref()) {
            self.engine(engine).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;
    use carrier_core::model::TeamRole;

    use super::*;

    #[test]
    fn a_user_wins_over_the_team_and_the_team_over_everyone() {
        let settings = json!({
            "teams": [{ "team_id": "t", "engine": { "kind": "agent", "agent_id": "a" }, "tools": ["workflows"],
                        "caps": { "messages": 5 } }],
            "users": [{ "user_id": "ann", "tools": [], "caps": { "period": "month", "tokens": 9 } },
                      { "user_id": "bob" }],
        });
        let settings: ChatSettings = serde_json::from_value(settings).unwrap();
        settings.check().unwrap();
        let person = |id: &str, team: Option<&str>| Subject {
            id: id.into(),
            name: None,
            email: None,
            is_super_admin: false,
            team: team.map(|team| (team.into(), TeamRole::Member)),
            roles: BTreeSet::new(),
            approvals: Default::default(),
        };
        let (ann, bob, eve) = (person("ann", Some("t")), person("bob", Some("t")), person("eve", None));
        assert_eq!(settings.tools_for(Some(&ann)), Some(&[][..]));
        assert_eq!(settings.tools_for(Some(&bob)), Some(&["workflows".to_owned()][..]));
        assert_eq!((settings.tools_for(Some(&eve)), settings.tools_for(None)), (None, None));
        assert_eq!(settings.engine_for(Some(&ann)), &Engine::Agent { agent_id: "a".into() });
        assert_eq!(settings.engine_for(Some(&eve)), &Engine::default());
        assert_eq!(settings.user_caps(Some(&ann)).unwrap().period, Period::Month);
        assert_eq!(settings.team_caps(Some(&ann)).unwrap().messages, Some(5));
    }

    #[test]
    fn mistakes_are_named() {
        for (value, expected) in [
            (json!({ "users": [{ "user_id": "a" }, { "user_id": "a" }] }), "'a' is there twice"),
            (json!({ "teams": [{ "team_id": "t", "caps": { "tokens": 0 } }] }), "more than 0"),
            (json!({ "prices": [{ "model": "m", "input": -1.0, "output": 1.0 }] }), "below 0"),
        ] {
            let settings: ChatSettings = serde_json::from_value(value).unwrap();
            let error = settings.check().unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }
}
