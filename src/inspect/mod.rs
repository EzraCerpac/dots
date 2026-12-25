use std::process::Command;

use serde::de::DeserializeOwned;

use crate::Fail;
use crate::run::{Issue, Outcome, Run, exit_code};

pub mod packages;
mod retirement;
mod status;
mod test_command;

pub use retirement::retire_dotfiles;
pub use status::status;
pub use test_command::test;

fn startup_error(run: Run<'_>, error: Fail, next: &str) -> u8 {
    if run.cancelled() {
        return run.end(130);
    }
    let diagnostic = format!("dots: {error}");
    eprintln!("{diagnostic}");
    let startup = run.start("Startup");
    run.issue(startup, Issue::new(diagnostic, next));
    run.finish(startup, Outcome::Failed);
    run.end(error.status)
}

fn read_json<T: DeserializeOwned>(
    run: &Run<'_>,
    command: Command,
    action: &str,
) -> Result<T, Fail> {
    let output = run
        .probe(command)
        .map_err(|error| Fail::new(1, format!("could not {action}: {error}")))?;
    if !output.status.success() {
        return Err(Fail::new(
            1,
            format!(
                "could not {action}: mise exited {}",
                exit_code(output.status)
            ),
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(|error| {
        Fail::new(
            1,
            format!(
                "could not {action}: invalid mise response at line {}, column {}",
                error.line(),
                error.column(),
            ),
        )
    })
}
