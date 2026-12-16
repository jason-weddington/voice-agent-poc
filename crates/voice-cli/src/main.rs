//! Thin CLI entry point delegating to `voice_engine::cli`.

use std::process::ExitCode;

fn main() -> ExitCode {
    voice_engine::cli::run_from_env()
}
