use std::sync::Arc;

use carrier_core::{json, Error, Object, Result, Value};

use super::compile::read_range;
use super::grid::{check_fingerprint, matches, project, same, to_records};
use super::Session;
use crate::compute::check_read;
use crate::executor::Executor;
use crate::model::{DataSourceDefinition, OnMissingRead, ReadMode, SheetBinding};
use crate::text::describe;

/// Run a read binding: records for `rows`, one record or null for
/// `row_by_key`, the value grid for `cells`.
pub(crate) async fn read(
    executor: &Executor,
    source: &Arc<DataSourceDefinition>,
    binding: &SheetBinding,
    params: Object,
) -> Result<Value> {
    let Some(spec) = &binding.read else {
        return Err(Error::Invalid(format!("binding '{}' is not a read binding", binding.name)));
    };
    let session = Session::new(executor, source, binding, params)?;
    let range = read_range(binding, spec);
    let table = session.table(&range).await?;
    if spec.mode == ReadMode::Cells {
        // Nothing here is found by column, so there is no header row to check.
        return Ok(json!({ "range": table.range.unwrap_or(range), "values": table.grid }));
    }
    check_fingerprint(&table.headers, &binding.schema.fingerprint)?;
    let mut records = to_records(table.grid.get(1..).unwrap_or_default(), &table.headers);

    if let Some(compute) = &binding.compute {
        // The transform sees no column the binding does not name.
        let records = project(records, &spec.columns);
        let output = session.transform().run_stored(binding, compute, &records, &session.params).await?;
        check_read(&output, compute.output_shape)
            .map_err(|e| Error::Invalid(format!("binding '{}' returned the wrong shape: {e}", binding.name)))?;
        return Ok(output);
    }

    if spec.mode == ReadMode::RowByKey {
        let column = spec.key_column.as_deref().unwrap_or_default();
        let wanted = spec.key_value.as_ref().map(|v| v.resolve(&session.inputs)).transpose()?.unwrap_or_default();
        let found = records.into_iter().find(|r| same(r.get(column).unwrap_or(&Value::Null), &wanted));
        return match found {
            Some(record) => Ok(project(vec![record], &spec.columns).pop().map(Value::Object).unwrap_or_default()),
            None if spec.on_missing == OnMissingRead::Error => Err(Error::Invalid(format!(
                "no row in '{}' has {column} = {}",
                binding.document.sheet,
                describe(&wanted)
            ))),
            None => Ok(Value::Null),
        };
    }

    if let Some(filter) = &spec.filter {
        let mut kept = Vec::new();
        for record in records {
            if matches(&record, filter, &session.inputs)? {
                kept.push(record);
            }
        }
        records = kept;
    }
    if let Some(limit) = spec.limit.filter(|limit| *limit > 0) {
        records.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    }
    Ok(json!(project(records, &spec.columns)))
}
