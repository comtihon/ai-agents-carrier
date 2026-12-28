use carrier_core::{json, Value};

use crate::credentials::WORKSPACE_SCOPES;

/// `RAW`: a value starting with `=` stays text. Under `USER_ENTERED` text from
/// a ticket or a model would run as a formula with the reader's permissions.
const DEFAULT_INPUT: &str = "RAW";

fn param(name: &str, kind: &str, required: bool, description: &str) -> Value {
    json!({"name": name, "type": kind, "required": required, "description": description})
}

/// The Sheets v4 operations of a `google-sheets` source.
///
/// Those that overwrite are marked destructive, their verb alone would not ask
/// for an approval. An append is marked harmless on purpose: it removes
/// nothing. It is tried once, a repeated append adds the rows twice.
pub fn google_sheets_operations() -> Value {
    let id = param("spreadsheet_id", "string", true, "Spreadsheet file id (the /spreadsheets/d/<id>/ part of its URL)");
    let range = param("range", "string", true, "A1 notation, e.g. 'Sheet1!A1:D20' or a named range");
    let render =
        param("value_render_option", "string", false, "FORMATTED_VALUE (default), UNFORMATTED_VALUE or FORMULA");
    let dates = param("date_time_render_option", "string", false, "SERIAL_NUMBER or FORMATTED_STRING");
    let mut input = param(
        "value_input_option",
        "string",
        false,
        "RAW (default — values stored as text) or USER_ENTERED (a value beginning with '=' becomes a live formula, so \
         only for values you trust).",
    );
    input["default"] = json!(DEFAULT_INPUT);
    let reading = json!({
        "valueRenderOption": "{params.value_render_option}",
        "dateTimeRenderOption": "{params.date_time_render_option}",
    });
    json!([
        {
            "name": "get_metadata",
            "method": "GET",
            "path": "/v4/spreadsheets/{params.spreadsheet_id}",
            // The whole document would carry every cell of every tab.
            "query_params": {"fields": "sheets(properties(sheetId,title,gridProperties)),namedRanges"},
            "params": [id],
            "description": "Tabs (id, title, size) and named ranges of a spreadsheet",
        },
        {
            "name": "get_values",
            "method": "GET",
            "path": "/v4/spreadsheets/{params.spreadsheet_id}/values/{params.range}",
            "query_params": reading,
            "params": [id, range, render, dates],
            "description": "Read one range of cells",
        },
        {
            "name": "batch_get_values",
            "method": "GET",
            "path": "/v4/spreadsheets/{params.spreadsheet_id}/values:batchGet",
            "query_params": reading,
            "params": [
                id, param("ranges", "array", true, "A1 ranges to read, e.g. ['Sheet1!A:A', 'Sheet2!B2:C9']"), render, dates,
            ],
            "description": "Read several ranges in one call",
        },
        {
            "name": "update_values",
            "method": "PUT",
            "path": "/v4/spreadsheets/{params.spreadsheet_id}/values/{params.range}",
            "query_params": {"valueInputOption": "{params.value_input_option}"},
            "params": [id, range, param("values", "array", true, "Rows of cell values, e.g. [['a', 1], ['b', 2]]"), input],
            "destructive": true,
            "description": "Overwrite the cells of one range",
        },
        {
            "name": "batch_update_values",
            "method": "POST",
            "path": "/v4/spreadsheets/{params.spreadsheet_id}/values:batchUpdate",
            // Here the API takes `value_input_option` in the body.
            "params": [id, param("data", "array", true, "[{range, values}] entries, one per range to write"), input],
            "destructive": true,
            "description": "Overwrite several ranges in one call",
        },
        {
            "name": "append_values",
            "method": "POST",
            "path": "/v4/spreadsheets/{params.spreadsheet_id}/values/{params.range}:append",
            "query_params": {
                "valueInputOption": "{params.value_input_option}",
                "insertDataOption": "{params.insert_data_option}",
            },
            "params": [
                id, range, param("values", "array", true, "Rows to append, e.g. [['a', 1], ['b', 2]]"), input,
                param("insert_data_option", "string", false, "OVERWRITE (default) or INSERT_ROWS"),
            ],
            "destructive": false,
            "retries": {"attempts": 1},
            "description": "Append rows after the last row of a range",
        },
    ])
}

/// A `google-sheets` source ready to be saved; `service_account` is the
/// address its spreadsheets are shared with.
pub fn google_sheets_template(service_account: Option<&str>) -> Value {
    let address = service_account.unwrap_or("the backend service account");
    json!({
        "id": "google-sheets",
        "name": "Google Sheets",
        "description": format!("Read and write Google Sheets. Each spreadsheet must be shared with {address}."),
        "kind": "http",
        "base_url": "https://sheets.googleapis.com",
        "auth": {"type": "google", "scopes": WORKSPACE_SCOPES},
        "operations": google_sheets_operations(),
        "service_account": service_account.unwrap_or_default(),
        "default_value_input_option": DEFAULT_INPUT,
    })
}
