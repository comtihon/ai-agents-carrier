//! JMESPath over JSON whose keys have an order.
//!
//! The library sorts the keys of every object. The order is part of the result
//! here: it is the order of the columns of a file.

use std::collections::HashMap;

use carrier_core::{Object, Value};
use jmespath::ast::Ast;

/// The value `expression` finds; a bad expression or a missing field is null.
pub(crate) fn search(expression: &str, data: &Value) -> Value {
    let Ok(compiled) = jmespath::compile(expression) else { return Value::Null };
    let found = compiled.search(data).ok().and_then(|value| serde_json::to_value(&*value).ok());
    let mut found = found.unwrap_or_default();
    if matches!(found, Value::Object(_) | Value::Array(_)) {
        let mut ranks = Ranks::default();
        ranks.add_data(data);
        ranks.add_expression(compiled.as_ast());
        ranks.sort(&mut found);
    }
    found
}

/// Where keys stand in the expression, else in the data.
///
/// An object of the result either was built by a `{key: ...}` of the expression
/// or comes from the data, where objects with the same keys have the same
/// order. Only one that `merge` put together has neither; it is sorted by
/// where each key was first seen.
#[derive(Default)]
struct Ranks<'a> {
    /// By the sorted keys of an object, its keys in order.
    objects: HashMap<Vec<&'a str>, Vec<&'a str>>,
    first_seen: HashMap<&'a str, usize>,
}

impl<'a> Ranks<'a> {
    fn add(&mut self, keys: Vec<&'a str>) {
        for key in &keys {
            let next = self.first_seen.len();
            self.first_seen.entry(key).or_insert(next);
        }
        self.objects.insert(sorted(&keys), keys);
    }

    fn add_expression(&mut self, ast: &'a Ast) {
        match ast {
            Ast::MultiHash { elements, .. } => {
                self.add(elements.iter().map(|pair| pair.key.as_str()).collect());
                elements.iter().for_each(|pair| self.add_expression(&pair.value));
            }
            Ast::MultiList { elements: nodes, .. } | Ast::Function { args: nodes, .. } => {
                nodes.iter().for_each(|node| self.add_expression(node));
            }
            Ast::Comparison { lhs, rhs, .. }
            | Ast::Projection { lhs, rhs, .. }
            | Ast::And { lhs, rhs, .. }
            | Ast::Or { lhs, rhs, .. }
            | Ast::Subexpr { lhs, rhs, .. }
            | Ast::Condition { predicate: lhs, then: rhs, .. } => {
                self.add_expression(lhs);
                self.add_expression(rhs);
            }
            Ast::Expref { ast: node, .. }
            | Ast::Flatten { node, .. }
            | Ast::Not { node, .. }
            | Ast::ObjectValues { node, .. } => self.add_expression(node),
            Ast::Identity { .. } | Ast::Field { .. } | Ast::Index { .. } | Ast::Literal { .. } | Ast::Slice { .. } => {}
        }
    }

    fn add_data(&mut self, data: &'a Value) {
        match data {
            Value::Object(fields) => {
                let keys: Vec<&str> = fields.keys().map(String::as_str).collect();
                if !self.objects.contains_key(&sorted(&keys)) {
                    self.add(keys);
                }
                fields.values().for_each(|value| self.add_data(value));
            }
            Value::Array(items) => items.iter().for_each(|item| self.add_data(item)),
            _ => {}
        }
    }

    fn sort(&self, value: &mut Value) {
        match value {
            Value::Object(fields) => {
                let sorted: Vec<&str> = fields.keys().map(String::as_str).collect();
                let order: Vec<String> = match self.objects.get(&sorted) {
                    Some(order) => order.iter().map(|key| (*key).to_owned()).collect(),
                    None => {
                        let mut order: Vec<String> = fields.keys().cloned().collect();
                        order.sort_by_key(|key| self.first_seen.get(key.as_str()).copied().unwrap_or(usize::MAX));
                        order
                    }
                };
                let mut ordered = Object::with_capacity(fields.len());
                for key in order {
                    if let Some(mut value) = fields.get_mut(&key).map(Value::take) {
                        self.sort(&mut value);
                        ordered.insert(key, value);
                    }
                }
                *fields = ordered;
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.sort(item)),
            _ => {}
        }
    }
}

fn sorted<'a>(keys: &[&'a str]) -> Vec<&'a str> {
    let mut keys = keys.to_vec();
    keys.sort_unstable();
    keys
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    #[test]
    fn keys_keep_the_order_of_the_expression_and_of_the_data() {
        let data = json!({"orders": [
            {"no": 1, "buyer": {"name": "Ann", "city": "Berlin"}, "amount": 2.5},
            {"no": 2, "buyer": {"name": "Bob", "city": "Bonn"}, "amount": 1},
        ], "meta": {"total": 2, "page": 1}});
        for (expression, expected) in [
            (
                "orders[].{id: no, customer: buyer.name, total: amount}",
                r#"[{"id":1,"customer":"Ann","total":2.5},{"id":2,"customer":"Bob","total":1}]"#,
            ),
            ("orders[?no == `2`].buyer", r#"[{"name":"Bob","city":"Bonn"}]"#),
            ("sort_by(orders, &amount)[0].{z: buyer, a: no}", r#"{"z":{"name":"Bob","city":"Bonn"},"a":2}"#),
            ("merge(meta, {extra: `1`, alpha: `2`})", r#"{"total":2,"page":1,"extra":1,"alpha":2}"#),
            ("orders[*].no", "[1,2]"),
            ("nothing", "null"),
            ("not [ valid", "null"),
        ] {
            assert_eq!(search(expression, &data).to_string(), expected, "{expression}");
        }
    }
}
