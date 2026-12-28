use std::collections::{BTreeMap, BTreeSet};

use carrier_core::{Error, Result};

use crate::model::{DataSourceDefinition, OperationDefinition};
use crate::template::references;

/// The operations a call needs, in levels: each depends only on earlier ones.
/// The last level is the target alone.
#[derive(Debug)]
pub(super) struct Plan<'a> {
    pub levels: Vec<Vec<&'a OperationDefinition>>,
}

pub(super) fn find<'a>(source: &'a DataSourceDefinition, operation: &str) -> Result<&'a OperationDefinition> {
    source
        .operation(operation)
        .ok_or_else(|| Error::Invalid(format!("Data source '{}' has no operation '{operation}'", source.id)))
}

impl<'a> Plan<'a> {
    pub fn new(source: &'a DataSourceDefinition, target: &str) -> Result<Self> {
        let mut upstream: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut open = vec![find(source, target)?];
        while let Some(op) = open.pop() {
            if upstream.contains_key(op.name.as_str()) {
                continue;
            }
            let needed: Vec<_> = references(op).iter().filter_map(|r| source.operation(&r.head)).collect();
            upstream.insert(&op.name, needed.iter().map(|op| op.name.as_str()).collect());
            open.extend(needed);
        }
        let mut levels = Vec::new();
        while !upstream.is_empty() {
            let ready: BTreeSet<&str> =
                upstream.iter().filter(|(_, up)| up.is_empty()).map(|(name, _)| *name).collect();
            if ready.is_empty() {
                let names: Vec<_> = upstream.into_keys().collect();
                return Err(Error::Invalid(format!("Cyclic operation dependencies: {}", names.join(", "))));
            }
            upstream.retain(|name, _| !ready.contains(name));
            upstream.values_mut().for_each(|up| up.retain(|name| !ready.contains(name)));
            levels.push(ready.into_iter().filter_map(|name| source.operation(name)).collect());
        }
        Ok(Self { levels })
    }

    pub fn operations(&self) -> Vec<&'a OperationDefinition> {
        self.levels.iter().flatten().copied().collect()
    }
}
