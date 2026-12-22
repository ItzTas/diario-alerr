use std::error::Error;
use std::ffi::OsString;
use std::process::ExitCode;
use std::time::Duration;

use chrono::Utc;
use diario_alerr::config::Config;
use diario_alerr::store::check_database_url;
use monitor_hub_sdk::settings::{Problem, VALIDATE_SETTINGS_ARG, answer};
use monitor_hub_sdk::{NOT_LAUNCHED_BY_HUB, launched_by_hub, logging};
use tokio::runtime::{Builder, Runtime};
use tracing::error;

const RUNTIME_SHUTDOWN_LIMIT: Duration = Duration::from_millis(500);

fn main() -> ExitCode {
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    if arguments == [VALIDATE_SETTINGS_ARG] {
        return validate_settings();
    }
    if !launched_as_monitor(&arguments) {
        eprintln!("{NOT_LAUNCHED_BY_HUB}");
        return ExitCode::FAILURE;
    }
    if let Err(err) = logging::init("info") {
        eprintln!("cannot start logging: {err}");
        return ExitCode::FAILURE;
    }
    let Some(runtime) = runtime() else {
        return ExitCode::FAILURE;
    };
    let result = runtime.block_on(diario_alerr::app::run());
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_LIMIT);
    let Err(err) = result else {
        return ExitCode::SUCCESS;
    };
    error!(error = &*err as &dyn Error, "fatal");
    ExitCode::FAILURE
}

fn launched_as_monitor(arguments: &[OsString]) -> bool {
    arguments == ["monitor"] && launched_by_hub()
}

fn validate_settings() -> ExitCode {
    let config = match Config::load(Utc::now()) {
        Ok(config) => config,
        Err(invalid) => return answer(invalid.problems()),
    };
    let Err(err) = check_database_url(&config.database_url) else {
        return answer(&[]);
    };
    answer(&[Problem::new("database_url", err.to_string())])
}

fn runtime() -> Option<Runtime> {
    Builder::new_multi_thread()
        .enable_all()
        .build()
        .inspect_err(|err| error!(error = err as &dyn Error, "cannot start the async runtime"))
        .ok()
}
