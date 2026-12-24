//! The `carrier` program itself.

use std::io::Write;
use std::process::{Command, Stdio};

use carrier_core::{json, Value};
use carrier_server::app::Foundation;

use crate::support::Api;

fn carrier() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_carrier"));
    command.env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Windows cannot start sockets without it.
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
}

/// Without that branch in `main`, login scripts would run in the process that
/// holds every secret.
#[tokio::test]
async fn it_is_the_login_script_worker() {
    let mut foundation = Foundation::memory(&[("AUTH_LOGIN_SCRIPT_TIMEOUT_MS", "30000")]).unwrap();
    foundation.login_worker = Some(env!("CARGO_BIN_EXE_carrier").into());
    let api = Api::from(foundation, Vec::new()).await;
    let body = json!({
        "script": "function onLogin(ctx) { return { name: 'Hello ' + ctx.claims.group }; }",
        "claims": { "sub": "u1", "group": "blue" },
    });
    let answer = api.post("/api/v1/auth/login-script/test", body).await.expect(200);
    assert!(answer.to_string().contains("Hello blue"), "{answer}");

    // Started that way it does the one job and nothing else, even a bad one.
    let mut worker = carrier().arg("login-script-worker").spawn().unwrap();
    worker.stdin.take().unwrap().write_all(b"no job").unwrap();
    let output = worker.wait_with_output().unwrap();
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success() && answer["Err"].is_string(), "{answer}");
}

#[test]
fn it_explains_itself_and_refuses_what_it_does_not_know() {
    let help = carrier().arg("--help").output().unwrap();
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(help.status.success());
    for command in ["serve", "check", "healthcheck"] {
        assert!(text.contains(command), "{text}");
    }
    assert!(!carrier().arg("sevre").output().unwrap().status.success());
}

#[test]
fn a_health_check_of_nothing_fails() {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    assert!(!carrier().arg("healthcheck").env("PORT", free.to_string()).output().unwrap().status.success());
}

/// All of it is said before the database is needed.
#[test]
fn it_names_what_it_ignores_or_refuses_in_the_environment() {
    let output = carrier()
        .arg("check")
        .env("MONGODB_URI", "mongodb://127.0.0.1:1/?serverSelectionTimeoutMS=100&connectTimeoutMS=100")
        .envs([("DEBUG", "true"), ("SENTRY_DSN", "unit-test-no-dsn"), ("UNIT_TEST_TOKEN", "unit-test-token-value")])
        .env("TEMPLATE_ENV_ALLOWLIST", "REGION,UNIT_TEST_TOKEN")
        .output()
        .unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    for part in ["DEBUG has no effect", "SENTRY_DSN is not a valid DSN", "UNIT_TEST_TOKEN looks like a secret"] {
        assert!(log.contains(part), "{part}: {log}");
    }
    for value in ["unit-test-no-dsn", "unit-test-token-value"] {
        assert!(!log.contains(value), "{log}");
    }
}
