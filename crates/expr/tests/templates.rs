//! What a template can and cannot reach.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use carrier_expr::{lookup, python_str, render, render_value, truthy, Renderer};
use serde_json::{json, Map, Value};

fn state(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[test]
fn lookups_walk_data_only() {
    let on = state(json!({"event": {"user": {"name": "Ada"}}, "rows": [{"id": 7}], "n": 3, "s": "abc"}));
    for (template, expected) in [
        ("{event.user.name}", "Ada"),
        ("{event[user][name]}", "Ada"),
        ("{rows[0][id]}/{rows[0].id}", "7/7"),
        ("{n:>3}|{s[1]}", "  3|b"),
        ("{missing} {event.nope.deeper}", " "),
        ("{\"json\": 1} {n}", " 3"),
        ("{s.__class__}{__builtins__}", ""),
        ("{unbalanced {n}", "{unbalanced {n}"),
    ] {
        assert_eq!(render(template, &on), expected, "{template}");
    }
}

#[test]
fn env_shows_only_what_the_operator_allows() {
    let renderer = Renderer::new([("REGION".to_owned(), "eu".to_owned())]);
    let on = state(json!({"env": {"x": "from-state", "list": [1]}}));
    assert_eq!(renderer.render("{env.REGION}|{env.PATH}|{env.x}", &on), "eu||");
    assert_eq!(render("{env.REGION}{env.x}", &on), "");
    assert_eq!(renderer.render_value(&json!("{env.list}"), &on), json!(""));
    assert_eq!(renderer.render_value(&json!({"r": ["{env.REGION}"]}), &on), json!({"r": ["eu"]}));
}

#[test]
fn a_whole_placeholder_passes_structures_through() {
    let on = state(json!({"rows": [["a", 1], ["b", 2]], "body": {"range": "A2"}, "n": 5, "flag": true}));
    let template = json!({"values": "{rows}", "first": "{rows[0]}", "last": "{rows[-1]}", "payload": "{body}",
        "n": "{n}", "flag": "{flag}", "text": "rows: {rows}", "none": "{nope}", "keep": 3});
    assert_eq!(
        render_value(&template, &on),
        json!({"values": [["a", 1], ["b", 2]], "first": ["a", 1], "last": ["b", 2], "payload": {"range": "A2"},
            "n": "5", "flag": "True", "text": "rows: [['a', 1], ['b', 2]]", "none": "", "keep": 3})
    );
}

#[test]
fn a_data_stream_reference_renders_as_its_summary() {
    let on = state(json!({"contacts": {"__stream__": 1, "id": "ds_abc", "shape": "list", "items": 4000,
        "bytes": 1_000_000, "truncated": true, "source_id": "crm", "operation": "list", "preview": [{"secret": 1}]}}));
    let summary = "<data stream from crm.list: 4000 items, 976.6 KiB, truncated (incomplete); \
                   not inlined — read it in chunks>";
    assert_eq!(render_value(&json!("{contacts}"), &on), json!(summary));
    assert_eq!(render("{contacts:>5}|{contacts!s}", &on), format!("{summary}|{summary}"));
    assert_eq!(render("{contacts.items} {contacts[truncated]}", &on), "4000 True");
    assert_eq!(render("{contacts.preview}{contacts.preview[0]}{contacts.nope}{contacts._handle}", &on), "");
}

#[test]
fn strict_specs_keep_a_json_document_intact() {
    let on = state(json!({"c": "C1"}));
    let document = "{\"channel\": \"{c}\"}";
    assert_eq!(Renderer::default().strict_spec().render(document, &on), document);
    assert_eq!(render(document, &on), "");
}

#[test]
fn huge_widths_are_ignored() {
    let on = state(json!({"n": 1, "f": 1.5}));
    assert_eq!(render("{n:9999999999}|{n:>100000}|{f:.99999999f}", &on), "1|1|1.5");
}

#[test]
fn paths_reach_lists_and_stop_at_gaps() {
    let on = state(json!({"a": {"b": [{"c": 1}, null]}, "x y": 2}));
    for (path, expected) in [
        ("a.b[0].c", Some(json!(1))),
        ("a.b.0.c", Some(json!(1))),
        ("a.b[-2]", Some(json!({"c": 1}))),
        ("state.a.b[0].c", Some(json!(1))),
        (" x y ", Some(json!(2))),
        ("a.b[1]", None),
        ("a.b[9]", None),
        ("a.b.c", None),
        ("a.nope.c", None),
        ("", None),
    ] {
        assert_eq!(lookup(&on, path), expected.as_ref(), "{path}");
    }
    let shadowed = state(json!({"state": {"a": 1}, "a": 2}));
    assert_eq!(lookup(&shadowed, "state.a"), Some(&json!(1)));
}

#[test]
fn values_print_and_test_like_python() {
    for (value, text, truth) in [
        (json!(null), "None", false),
        (json!(true), "True", true),
        (json!(0), "0", false),
        (json!(0.0), "0.0", false),
        (json!(1e16), "1e+16", true),
        (json!(18_446_744_073_709_551_615_u64), "18446744073709551615", true),
        (json!(""), "", false),
        (json!("it's"), "it's", true),
        (json!([]), "[]", false),
        (json!({}), "{}", false),
        (json!(["it's", null, {"a": false}]), "[\"it's\", None, {'a': False}]", true),
    ] {
        assert_eq!(python_str(&value), text);
        assert_eq!(truthy(&value), truth, "{value}");
    }
}
