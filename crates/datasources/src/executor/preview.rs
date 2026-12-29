use std::collections::BTreeMap;
use std::sync::Arc;

use futures::{StreamExt, TryStreamExt};

use carrier_core::{Object, Result, Value};

use super::plan::{self, Plan};
use super::{Executor, Run};
use crate::jmes::search;
use crate::model::{DataSourceDefinition, OperationDefinition, ParamType};
use crate::params;
use crate::records::iterate;
use crate::risk::{ChangeKind, DestructivePlan};
use crate::template::Scope;
use crate::traffic::{self, Traffic};

/// Requests and values an approver is shown; the count is exact regardless.
const SHOWN: usize = 20;

/// Rows of a call that is not repeated. A write's payload is normally its one
/// list parameter; with none or several, any number would be a guess.
fn rows_of(op: &OperationDefinition, params: &Value) -> (u64, String) {
    let lists = op.params.iter().filter(|p| p.kind == ParamType::Array);
    let lists: Vec<_> = lists.filter_map(|p| Some((&p.name, params.get(&p.name)?.as_array()?.len()))).collect();
    match lists[..] {
        [(name, rows)] => (rows.max(1) as u64, format!("{rows} from `{name}`")),
        _ => (1, String::new()),
    }
}

impl Executor {
    /// What a destructive call would affect. The operations it depends on run
    /// for real, they name the targets; the call itself is rendered, not sent.
    ///
    /// They run again once it is approved, so an approval that waited an hour
    /// does not act on an hour-old list.
    pub async fn preview(
        &self,
        source: &Arc<DataSourceDefinition>,
        operation: &str,
        params: Object,
    ) -> Result<DestructivePlan> {
        if let Some(binding) = source.binding(operation).filter(|b| b.write.is_some()) {
            return crate::sheets::destructive_plan(self, source, binding, params).await;
        }
        let traffic = Arc::new(Traffic::default());
        let planned = self.targets(source, operation, params, &traffic).await;
        traffic::report(&self.0.usage, &traffic, &source.id, &self.1, planned.is_err()).await;
        planned
    }

    async fn targets(
        &self,
        source: &Arc<DataSourceDefinition>,
        operation: &str,
        params: Object,
        traffic: &Arc<Traffic>,
    ) -> Result<DestructivePlan> {
        let plan = Plan::new(source, operation)?;
        let op = plan::find(source, operation)?;
        let scope = Scope::new(params::prepare(&plan.operations(), params)?);
        let mut run = Run { source, scope, lists: BTreeMap::new(), traffic: Arc::clone(traffic) };
        self.resolve_upstream(&plan, &mut run).await?;

        let adapter = self.0.adapters.of(source);
        let change_kind = ChangeKind::of(op);
        let Some(fan) = run.fan_out(op)? else {
            let (affected_rows, rows_label) = rows_of(op, &run.scope.params);
            let given = run.scope.params.as_object().is_some_and(|p| !p.is_empty());
            return Ok(DestructivePlan {
                affected_rows,
                targets: vec![adapter.target(&run.call(op, None, None))?],
                sample: given.then(|| run.scope.params.clone()).into_iter().collect(),
                change_kind,
                details: Object::new(),
                rows_label,
            });
        };
        let elements: Vec<Value> = iterate(&**self.streams(), &fan.over).await?.take(SHOWN).try_collect().await?;
        let targets = elements.iter().map(|element| adapter.target(&run.call(op, Some((&fan.by.head, element)), None)));
        Ok(DestructivePlan {
            affected_rows: fan.over.items,
            targets: targets.collect::<Result<_>>()?,
            sample: elements.iter().map(|element| search(&fan.by.path, element)).collect(),
            change_kind,
            details: Object::new(),
            rows_label: String::new(),
        })
    }
}
