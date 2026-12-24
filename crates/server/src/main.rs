//! The `carrier` program; see [`carrier_server::cli`].

use std::process::ExitCode;

fn main() -> ExitCode {
    // Must come first: this program is also the sandbox login scripts run in.
    if carrier_auth::login::serve_login_script_worker() {
        return ExitCode::SUCCESS;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime.block_on(carrier_server::cli::run(&args, carrier_server::plugins::all())),
        Err(error) => {
            eprintln!("cannot start: {error}");
            ExitCode::FAILURE
        }
    }
}
