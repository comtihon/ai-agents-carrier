//! Login scripts in a process of their own. This program is both sides.
#![allow(clippy::unwrap_used)]

use std::time::Duration;

use carrier_auth::login::{serve_login_script_worker, LoginScript, ScriptEngine};
use carrier_core::json;

const CRASHED: &str = "the script ran out of memory or nested too deeply";

fn main() {
    if serve_login_script_worker() {
        return;
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(check());
}

async fn error_of(engine: &ScriptEngine, body: &str) -> String {
    let source = format!("function onLogin(ctx) {{ {body} }}");
    let script = LoginScript::load(&source, engine, "script").await.unwrap();
    script.run(&json!({})).await.unwrap_err()
}

async fn check() {
    let engine = |timeout| ScriptEngine::new(timeout, std::env::current_exe().ok());
    let patient = engine(Duration::from_secs(20));

    let source = "function onLogin(ctx) { return { name: ctx.claims.name + '\u{fc}' }; }";
    let script = LoginScript::load(source, &patient, "script").await.unwrap();
    let decision = script.run(&json!({"claims": {"name": "ann"}})).await.unwrap();
    assert_eq!(decision.name.as_deref(), Some("ann\u{fc}"));
    assert_eq!(error_of(&patient, "throw new Error('boom');").await, "boom");
    let broken = LoginScript::load("function onLogin(", &patient, "script").await.unwrap_err();
    assert!(broken.to_string().contains("script failed to load"), "{broken}");

    // Each of these ends the process it runs in.
    let nested = LoginScript::load(&"(".repeat(200_000), &patient, "script").await.unwrap_err();
    assert!(nested.to_string().contains(CRASHED), "{nested}");
    // Only Linux limits the memory.
    #[cfg(target_os = "linux")]
    assert_eq!(error_of(&patient, "let s = 'xxxxxxxx'; for (;;) s += s;").await, CRASHED);

    assert_eq!(error_of(&patient, "return { name: 'x'.repeat(5000000) };").await, "onLogin returned too much");

    // As many as run at once, none of which the engine can interrupt.
    let hasty = engine(Duration::from_millis(700));
    let stuck = "function onLogin() { return /^(a+)+$/.test('a'.repeat(60) + 'b'); }";
    let script = LoginScript::load(stuck, &hasty, "script").await.unwrap();
    let ctx = json!({});
    let runs = tokio::join!(script.run(&ctx), script.run(&ctx), script.run(&ctx), script.run(&ctx));
    for error in [runs.0, runs.1, runs.2, runs.3].map(Result::unwrap_err) {
        assert_eq!(error, "timed out after 700 ms");
    }
    // They were killed, so their places are free again.
    let script = LoginScript::load(source, &hasty, "script").await.unwrap();
    assert!(script.run(&json!({"claims": {"name": "ann"}})).await.is_ok());
}
