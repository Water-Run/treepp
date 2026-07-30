//! Process entry point for treepp.

#![forbid(unsafe_code)]
#![deny(warnings)]
#![deny(missing_docs)]

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use treepp::app::{Environment, SystemBannerProvider, SystemClock};

/// Builds the system application environment and returns treepp's exit status.
fn main() -> ExitCode {
    let stdout = io::stdout();
    let stdout_is_terminal = stdout.is_terminal();
    let mut stdout = stdout.lock();
    let stderr = io::stderr();
    let mut stderr = stderr.lock();
    let clock = SystemClock;
    let mut banner_provider = SystemBannerProvider;
    let mut environment = Environment {
        stdout: &mut stdout,
        stderr: &mut stderr,
        stdout_is_terminal,
        clock: &clock,
        banner_provider: &mut banner_provider,
    };

    ExitCode::from(treepp::app::run(std::env::args_os().skip(1), &mut environment).code())
}
