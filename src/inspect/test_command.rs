use std::ffi::OsString;

use crate::process::{Mise, is_executable};
use crate::report::Command;
use crate::run::{Issue, Outcome, Policy, Run, Sink, StageId, exit_code};
use crate::{Ctx, Fail};

pub fn test(ctx: &Ctx, args: &[OsString]) -> Result<u8, Fail> {
    let run = Run::begin(ctx, Sink::Report(Command::Test));
    if let Err(error) = crate::cli::require_config(&ctx.root) {
        return Ok(super::startup_error(
            run,
            error,
            "Create a configuration with dots init or set DOTS_ROOT, then rerun your original dots test command with the same arguments.",
        ));
    }
    if run.cancelled() {
        return Ok(run.end(130));
    }
    let stage = run.start("Configuration tests");
    let (status, diagnostic) = match run_tests(ctx, &run, stage, args) {
        Ok(status) => (
            status,
            format!("Configuration tests failed (exit {status})"),
        ),
        Err(error) => {
            if !run.cancelled() {
                eprintln!("dots: {error}");
            }
            (error.status, error.to_string())
        }
    };
    if status != 0 && !run.cancelled() {
        run.issue(
            stage,
            Issue::new(
                diagnostic,
                "Review the output and rerun dots test with the same arguments.",
            ),
        );
    }
    run.finish(
        stage,
        if run.cancelled() {
            Outcome::Cancelled
        } else if status == 0 {
            Outcome::Completed
        } else {
            Outcome::Failed
        },
    );
    Ok(run.end(status))
}

fn run_tests(ctx: &Ctx, run: &Run<'_>, stage: StageId, args: &[OsString]) -> Result<u8, Fail> {
    let mise = Mise::new(ctx)?;
    let script = ctx.root.path().join("tests/run");
    if !is_executable(&script) {
        return Err(Fail::new(
            1,
            format!("{} is missing or not executable", script.display()),
        ));
    }
    let command = mise.exec(&script, args)?;
    run.run(stage, command, Policy::Ordinary)
        .map(exit_code)
        .map_err(|error| Fail::new(1, format!("cannot run {}: {error}", script.display())))
}
