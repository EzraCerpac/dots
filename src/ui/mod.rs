mod reports;
pub(crate) use reports::{needs_attention, needs_terminal_escape};
pub(crate) use transcript::terminal_text;

use std::io;

use crate::report::Command;
use crate::{Args, Ctx, Fail};

pub fn reports(ctx: &Ctx, args: &Args) -> Result<u8, Fail> {
    let command = args.get_one::<String>("COMMAND").map(|name| {
        Command::ALL
            .into_iter()
            .find(|command| crate::cli::report_value(*command).matches(name, false))
            .expect("report command accepted by the CLI")
    });
    reports::list(
        &ctx.env,
        command,
        ctx.flags.verbose,
        &mut io::stdout().lock(),
    )
}

pub fn last(ctx: &Ctx, _args: &Args) -> Result<u8, Fail> {
    use crate::report::{self, Command};
    use std::io;

    let read_error = |error| Fail::new(1, format!("could not read saved update report: {error}"));
    let report = report::latest(&ctx.env, Command::Up)
        .map_err(read_error)?
        .ok_or_else(|| Fail::new(1, "no completed update report is available yet"))?;
    transcript::write_report(&mut io::stdout().lock(), &report, true)
        .map_err(|error| Fail::new(1, format!("could not write saved update report: {error}")))?;
    Ok(report.status)
}

pub mod transcript;
