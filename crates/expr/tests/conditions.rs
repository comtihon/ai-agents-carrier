//! What a condition may contain, and how it fails.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use carrier_expr::{Condition, Missing};
use serde_json::{json, Map, Value};

fn state(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn holds(source: &str, on: &Value) -> bool {
    Condition::parse(source).unwrap().eval(&state(on.clone()), Missing::Fallback)
}

fn parse_error(source: &str) -> String {
    Condition::parse(source).map(|c| panic!("{c:?} parses")).unwrap_err().message
}

/// Conditions found in `docs/`, `examples/`, `graphs/` and the tests of the Python version.
#[test]
fn conditions_in_use_parse() {
    for source in [
        "approved",
        "!approved",
        "item",
        "pr_url",
        "True",
        "gate1_approved",
        "_pr_closed_cancel",
        "score > 4 and status != 'skip'",
        "ready and score > 3",
        "len(hello_out) <= len(world_out)",
        "len(rows) > 100",
        "verdict == 'approve'",
        "severity == 'critical'",
        "ticket.get('found') is True",
        "triage['severity'] == 'high'",
        "run_status != \"completed\" or not approved",
        "(run_status != \"completed\" or not approved) and not needs_human and not _pr_closed_cancel",
        "build.get('action') == 'completed' and build.get('workflow_run', {}).get('conclusion') == 'failure' \
         and build.get('workflow_run', {}).get('head_branch') == 'main'",
    ] {
        if let Err(error) = Condition::parse(source) {
            panic!("{error}");
        }
    }
}

#[test]
fn unsupported_syntax_is_an_error_with_its_place() {
    for (source, message) in [
        ("", "the condition is empty (at character 1)"),
        ("a ==", "the expression is incomplete (at character 5)"),
        ("a = 1", "unexpected '='; compare with '==' (at character 3)"),
        ("a && !b", "unexpected '!'; write 'not' inside an expression (at character 6)"),
        ("!(a and b)", "'!' only negates a state key; use 'not (...)' (at character 1)"),
        (
            "ticket.severity == 'high'",
            "attributes cannot be read; write ['severity'] instead of .severity (at character 8)",
        ),
        ("open('/etc/passwd')", "function 'open' is not supported (at character 1)"),
        ("__import__('os')", "function '__import__' is not supported (at character 1)"),
        ("s.format(1)", "method 'format' is not supported (at character 3)"),
        ("s.__class__()", "method '__class__' is not supported (at character 3)"),
        ("(lambda: 1)()", "'lambda' is not supported here (at character 2)"),
        ("f(1)(2)", "function 'f' is not supported (at character 1)"),
        ("rows[0](2)", "only named functions can be called (at character 8)"),
        ("f'{a}'", "f-strings are not supported (at character 1)"),
        ("'abc", "the string is not closed (at character 1)"),
        ("(a", "expected ')' (at character 3)"),
        ("a b", "unexpected 'b' (at character 3)"),
        ("(x := 1)", "expected ')' (at character 4)"),
        ("len()", "len() does not take 0 arguments (at character 1)"),
        ("sorted(a, key=len)", "sorted() does not support the argument 'key' (at character 11)"),
        ("a $ b", "unexpected '$' (at character 3)"),
        ("a << 2", "unexpected comparison (at character 4)"),
        ("[*a]", "unexpected '*' (at character 2)"),
        ("ü.x()", "method 'x' is not supported (at character 3)"),
    ] {
        assert_eq!(parse_error(source), message, "{source}");
    }
}

/// A comprehension sees state, which `eval` with separate scopes hides in Python.
#[test]
fn comprehensions_see_state_and_shadow_it() {
    let on = json!({"rows": [{"score": 3}, {"score": 9}], "limit": 5, "row": "outer"});
    assert!(holds("any(row['score'] > limit for row in rows)", &on));
    assert!(holds("[row for row in [1]] == [1] and row == 'outer'", &on));
    assert!(!holds("any(row['score'] > limit * 2 for row in rows)", &on));
}

#[test]
fn a_missing_name_fails_a_route_and_is_none_on_finish() {
    let condition = Condition::parse("missing != 'x'").unwrap();
    assert!(!condition.eval(&Map::new(), Missing::Fallback));
    assert!(condition.eval(&Map::new(), Missing::AsNone));
    let error = condition.try_eval(&Map::new(), Missing::Fallback).unwrap_err();
    assert_eq!(error.to_string(), "condition 'missing != 'x'': 'missing' is not in state");
}

#[test]
fn operators_inside_strings_are_text() {
    assert!(holds("s == 'a && b || c === d'", &json!({"s": "a && b || c === d"})));
}

#[test]
fn names_are_the_state_keys_read() {
    for (source, names) in [
        ("approved", vec!["approved"]),
        ("!approved", vec!["approved"]),
        ("my-key", vec!["my", "key", "my-key"]),
        ("len(rows) > limit and rows", vec!["rows", "limit"]),
        ("[x['y'] for x in rows if x in seen]", vec!["rows", "seen"]),
        ("any(a for a in b) or a", vec!["b", "a"]),
        ("ticket.get('key', other)", vec!["ticket", "other"]),
        ("'literal' == None", vec![]),
    ] {
        assert_eq!(Condition::parse(source).unwrap().names(), names, "{source}");
    }
}

#[test]
fn work_is_bounded() {
    let on = json!({"rows": vec![1; 1000], "s": "x".repeat(1000)});
    for source in [
        "len(range(10 ** 12)) > 0",
        "len('x' * 10 ** 12) > 0",
        "len([0] * 10 ** 12) > 0",
        "[1 for a in rows for b in rows for c in rows]",
        "[s * 1000 for a in rows for b in rows]",
        "all(rows == rows for a in rows for b in rows)",
        "10 ** 10 ** 10 > 0",
    ] {
        let started = std::time::Instant::now();
        let result = Condition::parse(source).unwrap().try_eval(&state(on.clone()), Missing::Fallback);
        assert!(result.is_err(), "{source}");
        assert!(started.elapsed().as_secs() < 20, "{source}: {:?}", started.elapsed());
    }
}

#[test]
fn depth_is_bounded_without_exhausting_the_stack() {
    let nest = |n: usize| format!("{}1{}", "(".repeat(n), ")".repeat(n));
    assert!(holds(&nest(50), &json!({})));
    assert!(parse_error(&nest(2000)).contains("nested too deeply"));
    assert!(parse_error(&"not ".repeat(2000)).contains("nested too deeply"));
    assert!(parse_error(&"-".repeat(9000)).contains("nested too deeply"));
    assert!(parse_error(&format!("a{}", "[0]".repeat(2000))).contains("nested too deeply"));
    // Long chains at every level of nesting.
    let mut source = "1".to_owned();
    for level in (2..50).rev() {
        source = format!("({source}){}", "+1".repeat(55 - level));
    }
    assert!(parse_error(&source).contains("too long"));
    assert!(holds(&vec!["1"; 50].join(" + "), &json!({})));
    assert!(holds(&vec!["a == 1"; 900].join(" or "), &json!({"a": 1})));
    assert!(parse_error(&"a ".repeat(20_000)).contains("longer than"));
}
