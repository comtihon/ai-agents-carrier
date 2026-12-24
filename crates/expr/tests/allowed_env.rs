//! In a program of its own: what templates may read is set once per process.

#![allow(clippy::unwrap_used)]

use carrier_expr::{allow_env, render, render_value};
use serde_json::{json, Map, Value};

fn env(name: &str, value: &str) -> [(String, String); 1] {
    [(name.to_owned(), value.to_owned())]
}

#[test]
fn templates_read_only_what_was_allowed_first() {
    let Value::Object(state) = json!({"env": {"REGION": "from state"}, "x": 1}) else { unreachable!() };
    assert_eq!(render("[{env.REGION}]", &state), "[]");
    assert!(allow_env(env("REGION", "eu")));
    assert!(!allow_env(env("OTHER", "late")));
    assert_eq!(render("{env.REGION}-{x}{env.OTHER}{env.PATH}", &state), "eu-1");
    assert_eq!(render_value(&json!({"region": "{env.REGION}"}), &Map::new()), json!({"region": "eu"}));
}
