/// The resolver functions as Python, for scripts of workflow steps that work
/// on a grid themselves. Standard library only: the sandbox has nothing else.
const RESOLVER: &str = include_str!("../../assets/sheet_resolver.py");

/// A script the platform keeps in the script library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryScript {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub code: String,
}

/// Id, name, description, body.
const ENTRIES: [[&str; 4]; 5] = [
    [
        "sheets-rows-to-records",
        "Sheets: rows to records",
        "Turn a Google Sheets value grid into records keyed by header name. state: {values (the grid BELOW the header \
         row), headers}. Pads every row to the header width first — the Sheets API drops trailing empty cells, so \
         naive zipping shifts data silently.",
        "output = sheets_rows_to_records(state[\"values\"], state[\"headers\"])",
    ],
    [
        "sheets-filter-records",
        "Sheets: filter records",
        "Apply a binding filter tree (and/or over eq ne lt lte gt gte in contains) to records. state: {records, \
         filter, params (values for any {\"from\": …} clause, keyed by state path)}.",
        "output = sheets_filter_records(\n    state[\"records\"], state.get(\"filter\"), state.get(\"params\") or {}\n)",
    ],
    [
        "sheets-resolve-row",
        "Sheets: resolve row by key",
        "Find the 1-based sheet row number whose key column matches a value. state: {values (the grid INCLUDING its \
         header row), key_column, key_value, header_row}. Returns null when nothing matches. Resolve and write in the \
         same step: an inserted row invalidates the number.",
        "output = sheets_resolve_row(\n    state[\"values\"], state[\"key_column\"], state[\"key_value\"],\n    \
         state.get(\"header_row\") or 1,\n)",
    ],
    [
        "sheets-build-write",
        "Sheets: build write payload",
        "Compose the {range, values} entries for batch_update_values (or a row for append_values) from a binding and \
         its resolved column values. state: {binding, resolved_values, row_number}. A column absent from \
         binding.write.columns is never touched.",
        "output = sheets_build_write(\n    state[\"binding\"], state[\"resolved_values\"], state.get(\"row_number\")\n)",
    ],
    [
        "sheets-check-fingerprint",
        "Sheets: check header fingerprint",
        "Raise unless the sheet's header row still hashes to the binding's recorded fingerprint. state: {headers, \
         fingerprint}. There is no fallback: a mismatch means every column position is suspect, and writing by \
         position anyway is how a sheet quietly gets corrupted.",
        "sheets_check_fingerprint(state[\"headers\"], state[\"fingerprint\"])\noutput = {\"ok\": True}",
    ],
];

/// Entries to publish whenever a binding is saved. The ids are stable:
/// workflow steps refer to them.
pub fn library() -> Vec<LibraryScript> {
    let entry = |[id, name, description, body]: [&'static str; 4]| LibraryScript {
        id,
        name,
        description,
        code: format!(
            "{}\n\n# --- library entry -------------------------------------------------\n# Everything above is shared \
             by the sheets-* scripts and maintained by carrier:\n# changes here are overwritten.\n{body}\n",
            RESOLVER.trim_end()
        ),
    };
    ENTRIES.into_iter().map(entry).collect()
}
