//! The ways an API hands out pages, one type per way.

use carrier_core::{json, Value};

use crate::model::{Paginate, PaginateType};
use crate::template::search;

/// Position in a walk over the pages of one operation.
pub(crate) trait Pager: Send {
    /// The argument that selects the page to fetch next, if it takes one.
    fn position(&self) -> Option<(String, Value)>;
    /// Move past a page: its raw response and how many items it held. False
    /// when it was the last one.
    fn advance(&mut self, raw: &Value, items: u64) -> bool;
    /// Whether 404 past the first page means the end. Django's paginator never
    /// answers with an empty page.
    fn ends_with_not_found(&self) -> bool {
        false
    }
}

struct Cursor {
    param: String,
    path: String,
    next: Option<Value>,
}

impl Pager for Cursor {
    fn position(&self) -> Option<(String, Value)> {
        self.next.clone().map(|cursor| (self.param.clone(), cursor))
    }

    fn advance(&mut self, raw: &Value, _items: u64) -> bool {
        self.next = Some(search(&self.path, raw)).filter(carrier_expr::truthy);
        self.next.is_some()
    }
}

/// Page numbers from 1, or the number of items fetched so far.
struct Counter {
    param: String,
    at: u64,
    by_items: bool,
}

impl Pager for Counter {
    fn position(&self) -> Option<(String, Value)> {
        Some((self.param.clone(), json!(self.at)))
    }

    fn advance(&mut self, _raw: &Value, items: u64) -> bool {
        self.at += if self.by_items { items } else { 1 };
        items > 0
    }

    fn ends_with_not_found(&self) -> bool {
        true
    }
}

/// The only page of an operation that declares no pagination.
struct Single;

impl Pager for Single {
    fn position(&self) -> Option<(String, Value)> {
        None
    }

    fn advance(&mut self, _raw: &Value, _items: u64) -> bool {
        false
    }
}

/// A walk that starts at the first page.
pub(crate) fn pager(paginate: Option<&Paginate>) -> Box<dyn Pager> {
    let Some(spec) = paginate else { return Box::new(Single) };
    let param = spec.param.clone();
    match spec.kind {
        PaginateType::Cursor => {
            Box::new(Cursor { param, path: spec.cursor_path.clone().unwrap_or_default(), next: None })
        }
        PaginateType::Page => Box::new(Counter { param, at: 1, by_items: false }),
        PaginateType::Offset => Box::new(Counter { param, at: 0, by_items: true }),
    }
}
