mod reports;
pub(crate) use reports::needs_terminal_escape;

use std::io;

use crate::report::Command;
use crate::{Args, Ctx, Fail};

pub fn reports(ctx: &Ctx, args: &Args) -> Result<u8, Fail> {
    let command = args.get_one::<String>("COMMAND").map(|name| {
        let cli = crate::cli::tree();
        let name = cli
            .find_subcommand(name)
            .map_or(name.as_str(), |cmd| cmd.get_name());
        Command::ALL
            .into_iter()
            .find(|command| command.name() == name)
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
