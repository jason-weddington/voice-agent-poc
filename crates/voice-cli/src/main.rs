//! Thin CLI entry point delegating to `voice_engine`.

use std::process::ExitCode;

fn main() -> ExitCode {
    match voice_engine::run_smoke_turn() {
        Ok(_) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
