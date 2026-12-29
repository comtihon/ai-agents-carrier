use std::sync::Arc;

use axum::Extension;
use carrier_usage::{Period, Question};

use super::StatisticsApi;
use crate::http::{ApiResult, Param, Params, Routes, User};
use crate::routes::answer;

type Api = Extension<Arc<StatisticsApi>>;

pub(super) fn all(api: Arc<StatisticsApi>, prefix: &str) -> Routes {
    Routes::default()
        .get("/statistics/agents", agents)
        .get("/statistics/runs", runs)
        .get("/statistics/datasources", datasources)
        .get("/statistics/events", events)
        .get("/statistics/runtimes", runtimes)
        .get("/statistics/runtimes/{key}/usage", runtime_usage)
        .get("/statistics/teams/{team_id}", team)
        .get("/statistics/scripts", scripts)
        .get("/statistics/scripts/{id}", script)
        .under(prefix)
        .provide(api)
}

fn question(params: &Params) -> ApiResult<Question> {
    let period = Period::named(params.text("period"))?;
    Ok(Question { period, include_system: params.flag("include_system")?.unwrap_or(true) })
}

/// `?top=`: rows of a ranking.
fn top(params: &Params) -> ApiResult<usize> {
    Ok(usize::try_from(params.number("top", 10, 1..=50)?).unwrap_or(10))
}

async fn agents(Extension(api): Api, User(caller): User, params: Params) -> ApiResult {
    let asked = question(&params)?;
    let active = api.active_agents().await?;
    answer(api.statistics.agents(&caller, asked, &active).await?)
}

async fn runs(Extension(api): Api, User(caller): User, params: Params) -> ApiResult {
    let (asked, top) = (question(&params)?, top(&params)?);
    let active = api.active_runs().await?;
    answer(api.statistics.runs(&caller, asked, top, &active).await?)
}

async fn datasources(Extension(api): Api, User(caller): User, params: Params) -> ApiResult {
    let asked = question(&params)?;
    answer(api.statistics.datasources(&caller, asked, &api.sources().await?).await?)
}

async fn events(Extension(api): Api, User(caller): User, params: Params) -> ApiResult {
    let (asked, top) = (question(&params)?, top(&params)?);
    answer(api.statistics.events(&caller, asked, top, &api.events().await?).await?)
}

async fn runtimes(Extension(api): Api, User(caller): User, params: Params) -> ApiResult {
    answer(api.statistics.runtimes(&caller, question(&params)?).await?)
}

async fn runtime_usage(
    Extension(api): Api,
    User(caller): User,
    Param(key): Param<String>,
    params: Params,
) -> ApiResult {
    answer(api.statistics.runtime_usage(&caller, question(&params)?, &key).await?)
}

async fn team(Extension(api): Api, User(caller): User, Param(id): Param<String>, params: Params) -> ApiResult {
    let asked = question(&params)?;
    let events: Vec<_> = api.events().await?.into_iter().map(|event| event.workflows).collect();
    answer(api.statistics.team(&caller, asked, &id, &events).await?)
}

async fn scripts(Extension(api): Api, User(caller): User, params: Params) -> ApiResult {
    let asked = question(&params)?;
    answer(api.statistics.scripts(&caller, asked, &api.scripts().await?).await?)
}

async fn script(Extension(api): Api, User(caller): User, Param(id): Param<String>, params: Params) -> ApiResult {
    let asked = question(&params)?;
    answer(api.statistics.script(&caller, asked, &api.scripts().await?, &id).await?)
}
