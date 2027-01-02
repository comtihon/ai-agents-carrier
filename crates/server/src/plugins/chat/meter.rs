//! What people use of the chat, against the caps a super admin set.
//!
//! The tokens are those of the usage ledger, which the statistics show as
//! well. What it does not know, messages and cost, is counted here: per user
//! and per team, for the day and for the month (UTC), so that a cap can change
//! its period at any time.

use std::collections::BTreeMap;
use std::sync::Arc;

use carrier_core::model::{Document, Subject};
use carrier_core::ports::{ChatResponse, Repository, Usage};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_usage::{day_start, month_start, Ledger, Spender, SpentOn};
use chrono::{DateTime, Days, Months, NaiveDate, NaiveTime, Utc};
use serde::{Deserialize, Serialize};

use crate::sections::{Caps, ChatSettings, Period, Price};

const MAX_RACES: usize = 20;
/// Days a finished period is kept.
const KEPT_DAYS: u64 = 62;
/// Part of a cap from which on people are warned.
const WARN_AT: f64 = 0.8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    User,
    Team,
}

/// What one user or team used in one period, besides tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Used {
    pub id: String,
    /// `user:<sub>` or `team:<id>`.
    spender: String,
    pub period: Period,
    /// The first day of the period.
    pub start: NaiveDate,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub messages: u64,
    /// Some of it was of a model without a known price.
    #[serde(default)]
    pub unpriced: bool,
}

impl Document for Used {
    const COLLECTION: &'static str = "chat_usage";
    const KIND: &'static str = "chat usage";

    fn id(&self) -> &str {
        &self.id
    }
}

/// An addition to what somebody used.
#[derive(Debug, Clone, Copy, Default)]
struct More {
    cost_usd: f64,
    messages: u64,
    unpriced: bool,
}

fn begin(period: Period, now: DateTime<Utc>) -> DateTime<Utc> {
    match period {
        Period::Day => day_start(now),
        Period::Month => month_start(now),
    }
}

fn start(period: Period, now: DateTime<Utc>) -> NaiveDate {
    begin(period, now).date_naive()
}

/// When the period that began on `start` is over.
fn end(period: Period, start: NaiveDate) -> DateTime<Utc> {
    let next = match period {
        Period::Day => start.checked_add_days(Days::new(1)),
        Period::Month => start.checked_add_months(Months::new(1)),
    };
    next.unwrap_or(start).and_time(NaiveTime::MIN).and_utc()
}

fn spender(kind: Kind, id: &str) -> String {
    match kind {
        Kind::User => format!("user:{id}"),
        Kind::Team => format!("team:{id}"),
    }
}

/// As the ledger knows them.
fn in_ledger(kind: Kind, id: &str) -> Spender {
    match kind {
        Kind::User => Spender::User(id.to_owned()),
        Kind::Team => Spender::Team(id.to_owned()),
    }
}

/// Everybody `person` spends for.
fn spenders(person: &Subject) -> impl Iterator<Item = (Kind, &str)> {
    let team = person.team.as_ref().map(|(team, _)| (Kind::Team, team.as_str()));
    [(Kind::User, person.id.as_str())].into_iter().chain(team)
}

/// `used` of `cap`.
fn part(used: f64, cap: Option<f64>) -> f64 {
    cap.map_or(0.0, |cap| used / cap)
}

#[allow(clippy::cast_precision_loss)] // Nobody uses 2^53 tokens.
fn number(count: u64) -> f64 {
    count as f64
}

/// How far a user or team is within its caps.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Standing {
    pub scope: Kind,
    pub id: String,
    pub period: Period,
    pub resets_at: DateTime<Utc>,
    pub caps: Option<Caps>,
    pub used: Value,
    /// Of the cap that is nearest to its end; 1 is all of it.
    pub part: f64,
    /// [`Self::part`] without the cap of messages.
    #[serde(skip)]
    budget: f64,
    /// `ok`, `warning`, `blocked`.
    pub state: &'static str,
}

impl Standing {
    pub fn is_blocked(&self) -> bool {
        self.part >= 1.0
    }

    pub fn is_near(&self) -> bool {
        self.part >= WARN_AT
    }

    /// For whoever may not go on.
    pub fn refusal(&self) -> String {
        let until = self.resets_at.format("%Y-%m-%d %H:%M UTC");
        format!("{} limit for the chat is used up until {until}", self.whose())
    }

    /// For whoever comes near the end.
    pub fn warning(&self) -> String {
        let (percent, until) = (self.part * 100.0, self.resets_at.format("%Y-%m-%d %H:%M UTC"));
        format!("{} limit for the chat is used up to {percent:.0} %; it begins anew on {until}", self.whose())
    }

    fn whose(&self) -> &'static str {
        match self.scope {
            Kind::User => "Your",
            Kind::Team => "Your team's",
        }
    }
}

/// The cap that is used up, if one is.
pub fn blocked(standings: &[Standing]) -> Option<&Standing> {
    // Whoever has two waits for the later one.
    standings.iter().filter(|standing| standing.is_blocked()).max_by_key(|standing| standing.resets_at)
}

/// The same for a turn nobody wrote a message for.
pub fn overspent(standings: &[Standing]) -> Option<&Standing> {
    standings.iter().filter(|standing| standing.budget >= 1.0).max_by_key(|standing| standing.resets_at)
}

#[derive(Clone)]
pub struct Meter {
    used: Arc<dyn Repository<Used>>,
    ledger: Arc<Ledger>,
}

impl Meter {
    pub fn new(used: Arc<dyn Repository<Used>>, ledger: Arc<Ledger>) -> Self {
        Self { used, ledger }
    }

    pub async fn message(&self, person: Option<&Subject>) -> Result<()> {
        self.add(person, More { messages: 1, ..More::default() }).await
    }

    /// Count what an answer cost: an estimate where the API of the model does
    /// not say. Its tokens are the ledger's to count.
    pub async fn answer(&self, person: Option<&Subject>, prices: &[Price], answer: &ChatResponse) -> Result<()> {
        let Usage { input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_usd } = answer.usage;
        let tokens = input_tokens + output_tokens + cache_read_tokens + cache_write_tokens;
        let price = prices.iter().find(|price| price.model.eq_ignore_ascii_case(&answer.model));
        let estimate = price.map(|price| {
            let cached = price.cached_input.unwrap_or(price.input);
            (number(input_tokens + cache_write_tokens) * price.input
                + number(cache_read_tokens) * cached
                + number(output_tokens) * price.output)
                / 1_000_000.0
        });
        let known = Some(cost_usd).filter(|cost| *cost > 0.0).or(estimate);
        let more = More { cost_usd: known.unwrap_or_default(), messages: 0, unpriced: known.is_none() && tokens > 0 };
        if more.cost_usd > 0.0 || more.unpriced {
            self.add(person, more).await?;
        }
        Ok(())
    }

    async fn add(&self, person: Option<&Subject>, more: More) -> Result<()> {
        let Some(person) = person else { return Ok(()) };
        let now = Utc::now();
        for (kind, id) in spenders(person) {
            for period in [Period::Day, Period::Month] {
                self.add_to(&spender(kind, id), period, start(period, now), more).await?;
            }
        }
        Ok(())
    }

    async fn add_to(&self, spender: &str, period: Period, start: NaiveDate, more: More) -> Result<()> {
        let id = document_id(spender, period, start);
        for _ in 0..MAX_RACES {
            let (mut used, version) = match self.used.get_versioned(&id).await? {
                Some(found) => (found.item, Some(found.version)),
                None => (nothing(spender, period, start), None),
            };
            used.cost_usd += more.cost_usd;
            used.messages += more.messages;
            used.unpriced |= more.unpriced;
            let written = match version {
                Some(version) => self.used.replace_version(&used, &version).await?,
                None => match self.used.insert(&used).await {
                    Err(Error::Conflict(_)) => false,
                    result => {
                        result?;
                        self.forget_old(spender, start).await?;
                        true
                    }
                },
            };
            if written {
                return Ok(());
            }
        }
        Err(Error::Conflict("the use of the chat is being counted by too many at once".into()))
    }

    async fn forget_old(&self, spender: &str, today: NaiveDate) -> Result<()> {
        let of_spender = Object::from_iter([("spender".to_owned(), json!(spender))]);
        for old in self.used.find(of_spender).await? {
            if old.start.checked_add_days(Days::new(KEPT_DAYS)).is_some_and(|kept| kept < today) {
                self.used.delete(&old.id).await?;
            }
        }
        Ok(())
    }

    /// `tokens`: used in the period of `caps`.
    async fn standing(&self, scope: Kind, id: &str, caps: Option<Caps>, tokens: u64) -> Result<Standing> {
        let period = caps.map(|caps| caps.period).unwrap_or_default();
        let (start, spender) = (start(period, Utc::now()), spender(scope, id));
        let used = self.used.get(&document_id(&spender, period, start)).await?;
        let used = used.unwrap_or_else(|| nothing(&spender, period, start));
        let limits = caps.unwrap_or_default();
        let budget = part(number(tokens), limits.tokens.map(number)).max(part(used.cost_usd, limits.cost_usd));
        let part = budget.max(part(number(used.messages), limits.messages.map(number)));
        let state = match part {
            part if part >= 1.0 => "blocked",
            part if part >= WARN_AT => "warning",
            _ => "ok",
        };
        Ok(Standing {
            scope,
            id: id.to_owned(),
            period,
            resets_at: end(period, start),
            caps,
            used: json!({
                "tokens": tokens,
                "cost_usd": used.cost_usd,
                "messages": used.messages,
                // What it cost is more than it says.
                "cost_incomplete": used.unpriced,
            }),
            part,
            budget,
            state,
        })
    }

    /// Where `person` and their team stand.
    pub async fn standings(&self, settings: &ChatSettings, person: Option<&Subject>) -> Result<Vec<Standing>> {
        let Some(subject) = person else { return Ok(Vec::new()) };
        let mut found = Vec::new();
        for (kind, id) in spenders(subject) {
            let caps = if kind == Kind::User { settings.user_caps(person) } else { settings.team_caps(person) };
            let since = begin(caps.map(|caps| caps.period).unwrap_or_default(), Utc::now());
            let tokens = self.ledger.spent(&in_ledger(kind, id), SpentOn::Chat, since).await?.total;
            found.push(self.standing(kind, id, caps, tokens).await?);
        }
        Ok(found)
    }

    /// Where everybody stands who has caps or used the chat in this month.
    pub async fn all(&self, settings: &ChatSettings) -> Result<Vec<Standing>> {
        let month = Object::from_iter([("start".to_owned(), json!(start(Period::Month, Utc::now())))]);
        let mut spenders: std::collections::BTreeSet<(Kind, String)> = Default::default();
        let mut tokens = BTreeMap::new();
        for period in [Period::Day, Period::Month] {
            let spent = self.ledger.spent_by_all(SpentOn::Chat, begin(period, Utc::now())).await?;
            spenders.extend(spent.keys().map(|spender| match spender {
                Spender::User(id) => (Kind::User, id.clone()),
                Spender::Team(id) => (Kind::Team, id.clone()),
            }));
            tokens.insert(period, spent);
        }
        for used in self.used.find(month).await? {
            match used.spender.split_once(':') {
                Some(("user", id)) => drop(spenders.insert((Kind::User, id.to_owned()))),
                Some((_, id)) => drop(spenders.insert((Kind::Team, id.to_owned()))),
                None => {}
            }
        }
        let user_caps = |id: &str| settings.users.iter().find(|rules| rules.user_id == id).and_then(|r| r.caps);
        let team_caps = |id: &str| settings.teams.iter().find(|rules| rules.team_id == id).and_then(|r| r.caps);
        spenders.extend(settings.users.iter().filter(|r| r.caps.is_some()).map(|r| (Kind::User, r.user_id.clone())));
        spenders.extend(settings.teams.iter().filter(|r| r.caps.is_some()).map(|r| (Kind::Team, r.team_id.clone())));
        let mut found = Vec::with_capacity(spenders.len());
        for (kind, id) in spenders {
            let caps = if kind == Kind::User { user_caps(&id) } else { team_caps(&id) };
            let period = caps.map(|caps| caps.period).unwrap_or_default();
            let tokens = tokens.get(&period).and_then(|spent| spent.get(&in_ledger(kind, &id)));
            found.push(self.standing(kind, &id, caps, tokens.map_or(0, |tokens| tokens.total)).await?);
        }
        Ok(found)
    }
}

fn document_id(spender: &str, period: Period, start: NaiveDate) -> String {
    let period = if period == Period::Day { "day" } else { "month" };
    format!("{spender}|{period}|{start}")
}

fn nothing(spender: &str, period: Period, start: NaiveDate) -> Used {
    Used {
        id: document_id(spender, period, start),
        spender: spender.to_owned(),
        period,
        start,
        cost_usd: 0.0,
        messages: 0,
        unpriced: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_end_at_midnight() {
        let now: DateTime<Utc> = "2026-12-31T23:10:00Z".parse().unwrap();
        let ends = |period| end(period, start(period, now)).to_rfc3339();
        assert_eq!(ends(Period::Day), "2027-01-01T00:00:00+00:00");
        assert_eq!(ends(Period::Month), "2027-01-01T00:00:00+00:00");
        assert_eq!(start(Period::Month, now).to_string(), "2026-12-01");
    }
}
