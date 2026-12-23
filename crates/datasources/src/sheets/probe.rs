use std::sync::Arc;

use serde::Serialize;

use carrier_core::{json, Error, Result, Value};

use super::compile::LAST_COLUMN;
use super::grid::{a1_range, header_fingerprint, headers_of};
use super::{call, cells_of};
use crate::executor::Executor;
use crate::model::DataSourceDefinition;

/// Enough rows for authors to recognise their own sheet.
const SAMPLE_ROWS: u64 = 5;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SheetTab {
    pub sheet_id: Option<i64>,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NamedRange {
    pub name: String,
    pub range: Value,
}

/// What the binding form needs to know about a spreadsheet.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SheetProbe {
    pub file_id: String,
    pub tabs: Vec<SheetTab>,
    pub named_ranges: Vec<NamedRange>,
    /// The tab that was read.
    pub sheet: String,
    pub sheet_id: Option<i64>,
    pub header_row: u64,
    pub headers: Vec<String>,
    /// Filled up to the header width.
    pub sample_rows: Vec<Vec<Value>>,
    pub fingerprint: String,
    pub range: String,
}

fn entries<'a>(metadata: &'a Value, field: &str) -> impl Iterator<Item = &'a Value> {
    metadata.get(field).and_then(Value::as_array).into_iter().flatten()
}

fn text(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or_default().to_owned()
}

/// Tabs, named ranges and the first rows of one tab (the first by default).
pub(crate) async fn probe(
    executor: &Executor,
    source: &Arc<DataSourceDefinition>,
    file_id: &str,
    sheet: Option<&str>,
    header_row: i64,
) -> Result<SheetProbe> {
    let metadata = call(executor, source, "get_metadata", json!({ "spreadsheet_id": file_id })).await?;
    let tabs: Vec<SheetTab> = entries(&metadata, "sheets")
        .map(|sheet| SheetTab {
            sheet_id: sheet.pointer("/properties/sheetId").and_then(Value::as_i64),
            title: text(sheet.pointer("/properties/title")),
        })
        .collect();
    let named_ranges = entries(&metadata, "namedRanges")
        .map(|range| NamedRange {
            name: text(range.get("name")),
            range: range.get("range").filter(|r| !r.is_null()).cloned().unwrap_or_else(|| json!({})),
        })
        .collect();

    let wanted = sheet.filter(|s| !s.is_empty()).or(tabs.first().map(|t| t.title.as_str())).unwrap_or_default();
    if wanted.is_empty() {
        return Err(Error::Invalid("that spreadsheet has no tabs".into()));
    }
    let Some(tab) = tabs.iter().find(|t| t.title == wanted).cloned() else {
        let mut titles: Vec<&str> = tabs.iter().map(|t| t.title.as_str()).collect();
        titles.sort_unstable();
        let titles = if titles.is_empty() { "(none)".to_owned() } else { titles.join(", ") };
        return Err(Error::Invalid(format!("'{wanted}' is not a tab of that spreadsheet. Tabs: {titles}")));
    };

    let first = u64::try_from(header_row).unwrap_or(1).max(1);
    let range = a1_range(&tab.title, &format!("A{first}"), &format!("{LAST_COLUMN}{}", first + SAMPLE_ROWS));
    let payload = call(
        executor,
        source,
        "get_values",
        json!({
            "spreadsheet_id": file_id, "range": range,
            "value_render_option": "UNFORMATTED_VALUE", "date_time_render_option": "FORMATTED_STRING",
        }),
    )
    .await?;
    let grid = cells_of(&payload)?;
    let headers = headers_of(&grid);
    let sample_rows = grid.into_iter().skip(1).map(|mut row| {
        row.resize(headers.len(), Value::String(String::new()));
        row
    });
    Ok(SheetProbe {
        file_id: file_id.to_owned(),
        tabs,
        named_ranges,
        sheet: tab.title,
        sheet_id: tab.sheet_id,
        header_row: first,
        sample_rows: sample_rows.collect(),
        fingerprint: header_fingerprint(&headers),
        headers,
        range,
    })
}
