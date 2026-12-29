//! `carrier [serve | check | healthcheck]`.

use std::net::Ipv4Addr;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use carrier_core::{Error, Result};
use carrier_net::mask::MaskingWriter;
use carrier_net::{HttpClient, HttpOptions};
use carrier_workflow::definition::Severity;
use tokio::net::TcpListener;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::EnvFilter;

use crate::app::{reporting, shutdown_signal, App, Foundation, Plugin};

const USAGE: &str = "usage: carrier [command]

  serve        run the backend (default)
  check        compile every stored workflow and print what is wrong with it;
               fails when one cannot be started; changes nothing
  healthcheck  whether the backend on this machine answers";

/// Values the process environment does not have come from here.
const DOTENV: &str = ".env";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Serve,
    Check,
    Healthcheck,
    Help,
}

fn command(args: &[String]) -> Result<Command> {
    match args {
        [] => Ok(Command::Serve),
        [one] => match one.as_str() {
            "serve" => Ok(Command::Serve),
            "check" => Ok(Command::Check),
            "healthcheck" => Ok(Command::Healthcheck),
            "help" | "--help" | "-h" => Ok(Command::Help),
            other => Err(Error::BadRequest(format!("unknown command '{other}'\n\n{USAGE}"))),
        },
        _ => Err(Error::BadRequest(format!("one command at most\n\n{USAGE}"))),
    }
}

/// Run the command `args` name. `plugins` are what `serve` and `check` know
/// besides the built-in step types.
pub async fn run(args: &[String], plugins: Vec<Box<dyn Plugin>>) -> ExitCode {
    let outcome = match command(args) {
        Ok(Command::Serve) => {
            let served = serve(plugins).await;
            served.inspect_err(|error| tracing::error!(%error, "carrier stopped")).map(|()| true)
        }
        Ok(Command::Check) => check(plugins).await,
        Ok(Command::Healthcheck) => healthcheck().await.map(|()| true),
        Ok(Command::Help) => {
            print(USAGE);
            Ok(true)
        }
        Err(error) => Err(error),
    };
    // On a thread that may block; a report that is lost changes nothing.
    let _ = tokio::task::spawn_blocking(reporting::finish).await;
    match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{}", carrier_net::mask::mask_text(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}

fn print(text: &str) {
    use std::io::Write;
    // A closed pipe is the reader's business.
    let _ = writeln!(std::io::stdout(), "{text}");
}

/// `RUST_LOG` selects what is logged. Known secrets are masked in all of it.
fn log_to(writer: impl Fn() -> Box<dyn std::io::Write> + Send + Sync + 'static) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let writer = move || MaskingWriter(writer());
    let lines = tracing_subscriber::fmt::layer().with_ansi(false).with_writer(writer).with_filter(filter);
    // Errors are reported whatever is logged.
    let errors = reporting::layer().with_filter(LevelFilter::ERROR);
    if tracing_subscriber::registry().with(lines).with(errors).try_init().is_ok() {
        std::panic::set_hook(Box::new(log_panic));
    }
}

/// A panic ends one task, not the process. Its message goes the way of every
/// other error, which masks secrets.
fn log_panic(panic: &std::panic::PanicHookInfo<'_>) {
    let payload = panic.payload();
    let message =
        payload.downcast_ref::<&str>().copied().or_else(|| payload.downcast_ref::<String>().map(String::as_str));
    let location = panic.location().map(ToString::to_string).unwrap_or_default();
    let backtrace = std::backtrace::Backtrace::capture();
    tracing::error!(location, %backtrace, "a task panicked: {}", message.unwrap_or("no message"));
}

async fn serve(plugins: Vec<Box<dyn Plugin>>) -> Result<()> {
    log_to(|| Box::new(std::io::stdout()));
    let app = App::build(Foundation::from_environment(Path::new(DOTENV)).await?, plugins).await?;
    let port = app.services.settings.app.port;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await;
    let listener = listener.map_err(|e| Error::Unavailable(format!("cannot listen on port {port}: {e}")))?;
    tracing::info!(port, "listening");
    app.serve(listener, shutdown_signal()).await
}

/// False when a workflow cannot be started.
async fn check(plugins: Vec<Box<dyn Plugin>>) -> Result<bool> {
    // The findings go to standard output, alone.
    log_to(|| Box::new(std::io::stderr()));
    let app = App::build(Foundation::from_environment(Path::new(DOTENV)).await?, plugins).await?;
    let (text, ok) = report(&app).await?;
    print(&text);
    Ok(ok)
}

/// What `carrier check` prints, and whether every stored workflow compiles.
/// Notices do not count against it. Writes nothing.
pub async fn report(app: &App) -> Result<(String, bool)> {
    let workflows = &app.services.stored_workflows;
    let problems = app.services.definitions.check_stored(&**workflows).await?;
    let mut lines = Vec::new();
    for problem in &problems {
        let kind = if problem.severity == Severity::Error { "error" } else { "notice" };
        let step = problem.step_id.as_ref().map_or_else(String::new, |id| format!(", step '{id}'"));
        lines.push(format!("{kind}: workflow '{}'{step}: {}", problem.workflow_id, problem.message));
    }
    let errors = problems.iter().filter(|p| p.severity == Severity::Error).count();
    lines.push(format!("{errors} errors, {} notices", problems.len() - errors));
    Ok((lines.join("\n"), errors == 0))
}

/// Reads only the port, so that it works while a dependency is down.
async fn healthcheck() -> Result<()> {
    let port = std::env::var("PORT").ok().and_then(|port| port.trim().parse::<u16>().ok()).unwrap_or(8000);
    let client = HttpClient::trusted(HttpOptions::default())?;
    let url = format!("http://127.0.0.1:{port}/health");
    let answer = client.request(reqwest::Method::GET, &url).timeout(Duration::from_secs(5)).send().await;
    let answer = answer.map_err(|e| Error::Unavailable(format!("{url}: {e}")))?;
    if answer.status().is_success() {
        return Ok(());
    }
    Err(Error::Unavailable(format!("{url} answered {}", answer.status())))
}
