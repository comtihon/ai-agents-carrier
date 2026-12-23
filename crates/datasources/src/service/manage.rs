use std::sync::{Mutex, PoisonError};

use carrier_auth::access::ScopeRequest;
use carrier_core::model::Caller;
use carrier_core::{Error, Result};

use super::{DataSourceService, UpdateSource};
use crate::model::{DataSourceDefinition, OperationDefinition};

/// Operations added to a source, and those it already had.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extended {
    pub added: Vec<String>,
    pub skipped: Vec<String>,
}

impl DataSourceService {
    /// The source a person or a model means by an id, a display name or a part
    /// of either. The refusal lists the candidates.
    pub async fn resolve(&self, caller: &Caller, query: &str) -> Result<DataSourceDefinition> {
        let sources = self.scoped.list(caller).await?;
        let wanted = query.to_lowercase();
        let exact = sources.iter().find(|s| s.id == query);
        if let Some(source) = exact.or_else(|| sources.iter().find(|s| s.name.to_lowercase() == wanted)) {
            return Ok(source.clone());
        }
        let similar = |s: &&DataSourceDefinition| [&s.id, &s.name].iter().any(|n| n.to_lowercase().contains(&wanted));
        let matches: Vec<&DataSourceDefinition> = sources.iter().filter(similar).collect();
        let listed = |sources: &[&DataSourceDefinition]| {
            let names: Vec<String> = sources.iter().map(|s| format!("{} ({})", s.id, s.name)).collect();
            names.join(", ")
        };
        match matches[..] {
            [one] => Ok(one.clone()),
            [] => {
                let all: Vec<&DataSourceDefinition> = sources.iter().collect();
                let available = if all.is_empty() { "none".to_owned() } else { listed(&all) };
                Err(Error::NotFound(format!("Data source '{query}' not found. Available: {available}")))
            }
            _ => Err(Error::Invalid(format!("Ambiguous — multiple matches: {}", listed(&matches)))),
        }
    }

    /// Add operations, leaving those whose names are taken as they are.
    pub async fn extend(&self, caller: &Caller, id: &str, operations: Vec<OperationDefinition>) -> Result<Extended> {
        let split = |source: &DataSourceDefinition| {
            let (taken, fresh): (Vec<_>, Vec<_>) =
                operations.iter().cloned().partition(|op| source.operation(&op.name).is_some());
            let names = |ops: &[OperationDefinition]| ops.iter().map(|op| op.name.clone()).collect();
            (Extended { added: names(&fresh), skipped: names(&taken) }, fresh)
        };
        let (done, fresh) = split(&self.scoped.get(caller, id).await?);
        if fresh.is_empty() {
            return Ok(done);
        }
        // Decided again on the version that is replaced.
        let done = Mutex::new(done);
        let body = |source: &DataSourceDefinition| {
            let (now, fresh) = split(source);
            *done.lock().unwrap_or_else(PoisonError::into_inner) = now;
            let operations = source.operations.iter().cloned().chain(fresh).collect();
            UpdateSource { operations: Some(operations), ..UpdateSource::default() }
        };
        self.change(caller, id, &ScopeRequest::default(), body).await?;
        Ok(done.into_inner().unwrap_or_else(PoisonError::into_inner))
    }
}
