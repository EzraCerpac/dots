//! The daily scheduled `dots up`: a launchd agent or systemd user timer that mise
//! installs from a declaration in the machine-local `config.local.toml`.

use std::fmt;
use std::io::{self, IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;

use serde_json::Value as Json;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Value};

use crate::bootstrap::private::{find, local, set};
use crate::config::{Root, passive, physical};
use crate::config_commands::{ExecutableOrigin, mise_shims};
use crate::process::{Mise, is_executable, isolate, mise_binary};
use crate::{Args, Ctx, Env, Fail};

const JOB: &str = "dots-up";
const TIMER: &str = "dots-up-timer";
/// Remembers a "no", so that `dots init` does not ask again.
const DECLINED: [&str; 2] = ["vars", "dots_auto_update"];
const DEFAULT: Time = Time { hour: 6, minute: 0 };
const PROMPT: &str =
    "Update this machine automatically every day? Enter for 06:00, a time as HH:MM, or n: ";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Time {
    hour: u8,
    minute: u8,
}

impl FromStr for Time {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let field = |text: &str, limit: u8| {
            (text.len() == 2 && text.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| text.parse().ok())
                .flatten()
                .filter(|value| *value < limit)
                .ok_or(())
        };
        let (hour, minute) = text.split_once(':').ok_or(())?;
        Ok(Self {
            hour: field(hour, 24)?,
            minute: field(minute, 60)?,
        })
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

#[derive(Clone, Copy, Debug)]
enum Platform {
    Launchd,
    Systemd,
}

impl Platform {
    fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Launchd
        } else {
            Self::Systemd
        }
    }

    fn table(self) -> [&'static str; 4] {
        match self {
            Self::Launchd => ["bootstrap", "macos", "launchd", "agents"],
            Self::Systemd => ["bootstrap", "linux", "systemd", "units"],
        }
    }

    /// The last name is the one that decides when the job runs.
    fn names(self) -> &'static [&'static str] {
        match self {
            Self::Launchd => &[JOB],
            Self::Systemd => &[JOB, TIMER],
        }
    }

    fn command(self, action: &'static str) -> [&'static str; 5] {
        let option = if action == "apply" { "--yes" } else { "--json" };
        match self {
            Self::Launchd => ["bootstrap", "macos", "launchd-agents", action, option],
            Self::Systemd => ["bootstrap", "linux", "systemd-units", action, option],
        }
    }

    /// The files mise writes, whatever XDG_CONFIG_HOME says.
    fn installed(self, env: &Env) -> Vec<PathBuf> {
        let Some(home) = env.home() else {
            return Vec::new();
        };
        let files: &[&str] = match self {
            Self::Launchd => &["Library/LaunchAgents/dev.mise.dots-up.plist"],
            Self::Systemd => &[
                ".config/systemd/user/dev.mise.dots-up.service",
                ".config/systemd/user/dev.mise.dots-up-timer.timer",
            ],
        };
        files
            .iter()
            .map(|file| home.join(file))
            .filter(|path| path.symlink_metadata().is_ok())
            .collect()
    }
}

/// Whether mise wrote this file for a scheduled `dots up`, not for another job
/// that has the same name.
fn ours(platform: Platform, file: &Path) -> bool {
    let dots = |program: &str| Path::new(program).ends_with("dots");
    match platform {
        Platform::Launchd => {
            let Ok(plist::Value::Dictionary(agent)) = plist::Value::from_file(file) else {
                return false;
            };
            !agent.contains_key("Program")
                && matches!(
                    agent.get("ProgramArguments").and_then(plist::Value::as_array).map(Vec::as_slice),
                    Some([program, up, plain]) if program.as_string().is_some_and(dots)
                        && up.as_string() == Some("up") && plain.as_string() == Some("--plain")
                )
        }
        Platform::Systemd => std::fs::read_to_string(file).is_ok_and(|text| {
            text.lines().any(|line| {
                line == "Unit=dev.mise.dots-up.service"
                    || line
                        .strip_prefix("ExecStart=:\"")
                        .and_then(|command| command.strip_suffix("\" up --plain"))
                        .is_some_and(dots)
            })
        }),
    }
}

/// What the scheduled run is started with. A job inherits no shell environment.
struct Job {
    program: String,
    environment: Vec<(&'static str, String)>,
}

type Entries = Vec<(&'static str, Vec<(&'static str, Value)>)>;

fn scheduled(platform: Platform, time: Time, job: &Job) -> Entries {
    let environment = |escape: fn(&str) -> String| {
        let mut table = InlineTable::new();
        for (key, value) in &job.environment {
            table.insert(*key, escape(value).into());
        }
        Value::InlineTable(table)
    };
    match platform {
        Platform::Launchd => {
            let mut at = InlineTable::new();
            at.insert("hour", i64::from(time.hour).into());
            at.insert("minute", i64::from(time.minute).into());
            vec![(
                JOB,
                vec![
                    ("program", job.program.as_str().into()),
                    ("args", Array::from_iter(["up", "--plain"]).into()),
                    ("start_calendar_interval", Value::InlineTable(at)),
                    ("environment", environment(str::to_owned)),
                ],
            )]
        }
        Platform::Systemd => {
            // `%` starts a specifier. The `:` prefix keeps `$` literal.
            let program = job
                .program
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%");
            vec![
                (
                    JOB,
                    vec![
                        ("type", "oneshot".into()),
                        ("exec_start", format!(":\"{program}\" up --plain").into()),
                        ("start", false.into()),
                        ("wanted_by", Array::new().into()),
                        ("environment", environment(|value| value.replace('%', "%%"))),
                    ],
                ),
                (
                    TIMER,
                    vec![
                        ("unit", JOB.into()),
                        ("on_calendar", format!("*-*-* {time}:00").into()),
                        ("persistent", true.into()),
                    ],
                ),
            ]
        }
    }
}

/// Entries that keep the job off, over a shared declaration too.
fn disabled(platform: Platform) -> Entries {
    platform
        .names()
        .iter()
        .map(|name| {
            let field = match platform {
                Platform::Launchd => ("skip", true.into()),
                Platform::Systemd => ("state", "absent".into()),
            };
            (*name, vec![field])
        })
        .collect()
}

fn remove(document: &mut DocumentMut, path: &[&str]) {
    let Some((key, parents)) = path.split_last() else {
        return;
    };
    let mut item = document.as_item_mut();
    for parent in parents {
        let Some(child) = item
            .as_table_like_mut()
            .and_then(|table| table.get_mut(parent))
        else {
            return;
        };
        item = child;
    }
    if let Some(table) = item.as_table_like_mut() {
        table.remove(key);
    }
}

/// Replace the job's entries in `document` with `entries`.
fn write(document: &mut DocumentMut, platform: Platform, entries: &Entries) -> Result<(), Fail> {
    let [a, b, c, d] = platform.table();
    for name in platform.names() {
        remove(document, &[a, b, c, d, name]);
    }
    for (name, fields) in entries {
        for (key, value) in fields {
            set(document, &[a, b, c, d, name, key], value.clone())?;
        }
    }
    Ok(())
}

fn isolated(platform: Platform, entries: &Entries) -> Result<DocumentMut, Fail> {
    let mut document = DocumentMut::new();
    write(&mut document, platform, entries)?;
    Ok(document)
}

/// One configuration file that declares the job.
#[derive(Debug)]
struct Declared {
    file: PathBuf,
    local: bool,
    off: bool,
    time: Option<Time>,
}

fn declared_time(platform: Platform, entry: &Item) -> Option<Time> {
    let entry = entry.as_table_like()?;
    match platform {
        Platform::Launchd => {
            let at = entry.get("start_calendar_interval")?.as_table_like()?;
            let field = |key: &str| u8::try_from(at.get(key)?.as_integer()?).ok();
            Some(Time {
                hour: field("hour").filter(|hour| *hour < 24)?,
                minute: field("minute").filter(|minute| *minute < 60)?,
            })
        }
        Platform::Systemd => entry
            .get("on_calendar")?
            .as_str()?
            .strip_prefix("*-*-* ")?
            .strip_suffix(":00")?
            .parse()
            .ok(),
    }
}

/// Where the active configuration files mention the job.
struct Declarations {
    /// The one that wins comes first.
    job: Vec<Declared>,
    /// A file whose `[bootstrap.services]` uses the job's name for a service.
    service: Option<PathBuf>,
}

impl Declarations {
    /// mise names the files of both kinds of declaration alike, so installing or
    /// removing the job must not hit another one.
    fn check_name(&self, platform: Platform, installed: &[PathBuf]) -> Result<(), String> {
        if let Some(file) = &self.service {
            return Err(format!(
                "bootstrap.services.{JOB} in {} uses the same name; rename that service",
                file.display()
            ));
        }
        match installed.iter().find(|file| !ours(platform, file)) {
            Some(file) if self.job.is_empty() => Err(format!(
                "{} belongs to another job; remove it first",
                file.display()
            )),
            _ => Ok(()),
        }
    }
}

/// Read the files that `mise config ls --json` lists.
fn declarations(ctx: &Ctx, platform: Platform, listing: &Json) -> Result<Declarations, Fail> {
    let invalid = || Fail::new(1, "mise returned an invalid configuration listing");
    let local = ctx.root.path().join("config.local.toml");
    let local = physical(&local).unwrap_or(local);
    let [a, b, c, d] = platform.table();
    let mut found = Vec::new();
    let mut service = None;
    for file in listing.as_array().ok_or_else(invalid)? {
        let path = Path::new(file["path"].as_str().ok_or_else(invalid)?);
        if path.extension().is_none_or(|extension| extension != "toml") {
            continue;
        }
        let document = passive::toml(path)?;
        if service.is_none() && find(&document, &["bootstrap", "services", JOB]).is_some() {
            service = Some(path.to_owned());
        }
        let entries: Vec<_> = platform
            .names()
            .iter()
            .map(|name| find(&document, &[a, b, c, d, name]))
            .collect();
        if entries.iter().all(Option::is_none) {
            continue;
        }
        let deciding = entries.last().copied().flatten();
        found.push(Declared {
            local: physical(path).is_ok_and(|path| path == local),
            off: deciding.is_some_and(|entry| {
                entry.get("skip").and_then(Item::as_bool) == Some(true)
                    || entry.get("state").and_then(Item::as_str) == Some("absent")
            }),
            time: deciding.and_then(|entry| declared_time(platform, entry)),
            file: path.to_owned(),
        });
    }
    Ok(Declarations {
        job: found,
        service,
    })
}

fn listed(ctx: &Ctx, mise: &Mise<'_>) -> Result<Declarations, Fail> {
    declarations(
        ctx,
        Platform::current(),
        &mise.json(["config", "ls", "--json"])?,
    )
}

/// The schedule for `dots status`, and whether it is in effect as declared.
/// `read` runs a mise command that prints JSON.
pub(crate) fn schedule(
    ctx: &Ctx,
    read: impl Fn(&[&str]) -> Result<Json, Fail>,
) -> Result<(bool, String), Fail> {
    let platform = Platform::current();
    let declared = declarations(ctx, platform, &read(&["config", "ls", "--json"])?)?.job;
    let Some(declared) = declared.first().filter(|declared| !declared.off) else {
        let left = platform.installed(&ctx.env);
        return Ok(match left.iter().find(|file| ours(platform, file)) {
            Some(file) => (
                false,
                format!(
                    "off, but {} is still installed; run dots auto-update off",
                    file.display()
                ),
            ),
            None => (true, "off".into()),
        });
    };
    let file = declared.file.display();
    let active = verify(platform, &read(&platform.command("status"))?);
    Ok(match (declared.time, active) {
        (Some(time), Ok(())) => (true, format!("on at {time}")),
        (None, Ok(())) => (true, format!("on, with the schedule in {file}")),
        (Some(time), Err(reason)) => (
            false,
            format!("declared at {time} but not active: {reason}; run dots auto-update {time}"),
        ),
        (None, Err(reason)) => (
            false,
            format!("declared in {file} but not active: {reason}"),
        ),
    })
}

/// Never a path that an upgrade removes.
fn program(ctx: &Ctx, mise: &Mise<'_>) -> Result<PathBuf, Fail> {
    let origin = ExecutableOrigin::current(&ctx.env)
        .map_err(|error| Fail::new(1, format!("could not locate the running dots: {error}")))?;
    match origin.installer {
        "mise" => {
            let configured = mise
                .command(["settings", "get", "shims_dir"])?
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .map(|path| path.trim().to_owned())
                .filter(|path| !path.is_empty());
            let shims = match (configured, ctx.env.home()) {
                (Some(path), Some(home)) => home.join(path),
                _ => mise_shims(&ctx.env)
                    .ok_or_else(|| Fail::usage("HOME is needed to find mise's shims"))?,
            };
            let shim = shims.join("dots");
            if !is_executable(&shim) {
                return Err(Fail::new(
                    1,
                    format!("{} is missing; run mise reshim", shim.display()),
                ));
            }
            Ok(shim)
        }
        "homebrew" => Ok(homebrew_link(&origin.path)),
        _ => Ok(origin.path),
    }
}

/// `PREFIX/Cellar/dots/VERSION/bin/dots` is linked from `PREFIX/bin/dots`.
fn homebrew_link(executable: &Path) -> PathBuf {
    executable
        .ancestors()
        .nth(5)
        .map_or_else(|| executable.to_owned(), |prefix| prefix.join("bin/dots"))
}

fn utf8(path: &Path) -> Result<String, Fail> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        Fail::usage(format!(
            "{} must be UTF-8 to schedule dots up",
            path.display()
        ))
    })
}

/// The root a process gets from this environment without `DOTS_ROOT` or `MISE_CONFIG_DIR`.
fn default_root(env: &Env) -> Result<Root, Fail> {
    let mut vars = env.vars.clone();
    for name in ["DOTS_ROOT", "MISE_CONFIG_DIR"] {
        vars.remove(std::ffi::OsStr::new(name));
    }
    Root::resolve(&Env {
        vars,
        cwd: env.cwd.clone(),
    })
}

fn job(ctx: &Ctx, mise: &Mise<'_>) -> Result<Job, Fail> {
    let env = &ctx.env;
    let binary = mise_binary(env)?;
    let home = env
        .home()
        .ok_or_else(|| Fail::usage("HOME is needed to schedule dots up"))?;
    let mut dirs = Vec::new();
    for dir in binary.parent().into_iter().map(Path::to_path_buf).chain([
        home.join(".local/bin"),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
        "/usr/bin".into(),
        "/bin".into(),
        "/usr/sbin".into(),
        "/sbin".into(),
    ]) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    let path = std::env::join_paths(&dirs)
        .map_err(|error| Fail::usage(format!("could not build the scheduled PATH: {error}")))?;
    let mut environment = vec![("PATH", utf8(Path::new(&path))?)];
    let custom = ctx.root.path() != default_root(env)?.path();
    if custom {
        let root = utf8(ctx.root.path())?;
        environment.push(("DOTS_ROOT", root.clone()));
        environment.push(("MISE_CONFIG_DIR", root));
    }
    // Without it, ~/.local/bin/mise wins over the mise that PATH starts with.
    let preferred = home.join(".local/bin/mise");
    if custom || (binary != preferred && is_executable(&preferred)) {
        environment.push(("DOTS_MISE_BIN", utf8(&binary)?));
    }
    // These move the configuration, its trust, the reports and mise's installs.
    for name in [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "MISE_DATA_DIR",
        "MISE_STATE_DIR",
        "MISE_INSTALLS_DIR",
        "MISE_SHIMS_DIR",
    ] {
        if let Some(value) = env.get(name).filter(|value| !value.is_empty()) {
            environment.push((name, utf8(Path::new(value))?));
        }
    }
    Ok(Job {
        program: utf8(&program(ctx, mise)?)?,
        environment,
    })
}

/// Run one native command on `declaration` alone. The error is one line.
fn native(mise: &Mise<'_>, args: &[&str], declaration: &DocumentMut) -> Result<Vec<u8>, String> {
    let mut command: Command = mise.command(args).map_err(|error| error.to_string())?;
    let _scratch = isolate(&mut command, declaration).map_err(|error| error.to_string())?;
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not run mise: {error}"))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr
        .lines()
        .find_map(|line| line.strip_prefix("mise ERROR "))
        .or_else(|| stderr.lines().rfind(|line| !line.trim().is_empty()));
    Err(line.map_or_else(|| format!("mise {}", output.status), str::to_owned))
}

/// mise skips launchd or systemd without failing when it cannot reach them.
/// The status may list other jobs too.
fn verify(platform: Platform, status: &Json) -> Result<(), String> {
    let (manager, list) = match platform {
        Platform::Launchd => (&status["launchd"], "agents"),
        Platform::Systemd => (&status["systemd"], "units"),
    };
    if manager["available"] != true {
        return Err(manager["reason"]
            .as_str()
            .unwrap_or("mise did not report the job")
            .to_owned());
    }
    for name in platform.names() {
        let entry = manager[list]
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["name"] == *name))
            .ok_or("mise did not report the job")?;
        let loaded = match platform {
            Platform::Launchd => entry["state"] == "loaded",
            Platform::Systemd => entry["desired"] == true,
        };
        if !loaded {
            return Err(match entry["state"].as_str() {
                Some("differs") => "an older version is installed".to_owned(),
                Some(state) => format!("it is {state}"),
                None => "mise did not load the job".to_owned(),
            });
        }
    }
    Ok(())
}

fn note_shared(shared: Option<&Declared>) {
    if let Some(shared) = shared {
        eprintln!(
            "dots: {} also declares this job; config.local.toml overrides it on this machine",
            shared.file.display()
        );
    }
}

/// Declare the job at `time` in `config.local.toml`, then have mise install it.
fn turn_on(ctx: &Ctx, time: Time) -> Result<(), Fail> {
    let platform = Platform::current();
    let failed = |reason: String| {
        Fail::new(
            1,
            format!(
                "could not turn on daily updates: {reason}; retry with dots auto-update {time}"
            ),
        )
    };
    let mise = Mise::new(ctx).map_err(|error| failed(error.to_string()))?;
    let job = job(ctx, &mise).map_err(|error| failed(error.to_string()))?;
    let declared = listed(ctx, &mise)?;
    declared
        .check_name(platform, &platform.installed(&ctx.env))
        .map_err(|reason| Fail::new(1, format!("could not turn on daily updates: {reason}")))?;
    let entries = scheduled(platform, time, &job);
    let mut config = local(ctx)?;
    write(&mut config.document, platform, &entries)?;
    remove(&mut config.document, &DECLINED);
    config.make_private();
    config.install()?;
    note_shared(declared.job.iter().find(|declared| !declared.local));

    let declaration = isolated(platform, &entries)?;
    native(&mise, &platform.command("apply"), &declaration).map_err(failed)?;
    let status = native(&mise, &platform.command("status"), &declaration).map_err(failed)?;
    let status = serde_json::from_slice(&status)
        .map_err(|_| failed("mise returned an invalid status".into()))?;
    verify(platform, &status).map_err(failed)
}

/// Remove the declaration, remember the "no", then remove the installed job. In
/// that order, a failure never leaves a declaration that reinstalls the job.
fn turn_off(ctx: &Ctx) -> Result<(), Fail> {
    let platform = Platform::current();
    let mise = Mise::new(ctx)?;
    let declared = listed(ctx, &mise)?;
    let installed = platform.installed(&ctx.env);
    if !installed.is_empty() {
        declared
            .check_name(platform, &installed)
            .map_err(|reason| {
                Fail::new(1, format!("could not turn off daily updates: {reason}"))
            })?;
    }
    let shared = declared
        .job
        .iter()
        .find(|declared| !declared.local && !declared.off);
    let absent = disabled(platform);
    let none = Entries::new();
    let mut config = local(ctx)?;
    let kept = if shared.is_some() { &absent } else { &none };
    write(&mut config.document, platform, kept)?;
    set(&mut config.document, &DECLINED, "off".into())?;
    config.make_private();
    config.install()?;
    note_shared(shared);

    if installed.is_empty() {
        return Ok(());
    }
    let failed = |reason: String| {
        Fail::new(
            1,
            format!(
                "could not remove the daily update job: {reason}; retry with dots auto-update off"
            ),
        )
    };
    match platform {
        Platform::Launchd => native(
            &mise,
            &["bootstrap", "services", "remove", JOB],
            &DocumentMut::new(),
        ),
        Platform::Systemd => native(
            &mise,
            &platform.command("apply"),
            &isolated(platform, &absent)?,
        ),
    }
    .map_err(failed)?;
    match platform.installed(&ctx.env).first() {
        Some(path) => Err(failed(format!("{} is still installed", path.display()))),
        None => Ok(()),
    }
}

pub fn auto_update(ctx: &Ctx, args: &Args) -> Result<u8, Fail> {
    match args.get_one::<String>("TIME").map(String::as_str) {
        None => {
            let mise = Mise::new(ctx)?;
            let (_, text) = schedule(ctx, |args| mise.json(args))?;
            println!("auto-update: {text}");
        }
        Some("off") => {
            turn_off(ctx)?;
            println!("auto-update: off");
        }
        Some(time) => {
            let time = time
                .parse()
                .map_err(|()| Fail::usage("give a 24-hour time as HH:MM, such as 06:00, or off"))?;
            turn_on(ctx, time)?;
            println!("auto-update: on at {time}");
        }
    }
    Ok(0)
}

fn ask() -> io::Result<Option<Time>> {
    loop {
        let mut stdout = io::stdout().lock();
        write!(stdout, "{PROMPT}")?;
        stdout.flush()?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            writeln!(stdout)?;
            return Ok(None);
        }
        match line.trim() {
            "" => return Ok(Some(DEFAULT)),
            "n" | "N" | "no" => return Ok(None),
            answer => {
                if let Ok(time) = answer.parse() {
                    return Ok(Some(time));
                }
                writeln!(stdout, "Use a time such as 06:00 or 18:30, or n.")?;
            }
        }
    }
}

fn try_offer(ctx: &Ctx) -> Result<(), Fail> {
    if find(&local(ctx)?.document, &DECLINED).is_some()
        || !listed(ctx, &Mise::new(ctx)?)?.job.is_empty()
    {
        return Ok(());
    }
    let answer =
        match ctx.env.get("DOTS_AUTO_UPDATE") {
            Some(value) if !value.is_empty() => match value.to_str() {
                Some("off") => None,
                value => Some(value.and_then(|value| value.parse().ok()).ok_or_else(|| {
                    Fail::usage("DOTS_AUTO_UPDATE must be off or a time as HH:MM")
                })?),
            },
            _ if io::stdin().is_terminal() && io::stdout().is_terminal() => {
                ask().map_err(|error| Fail::new(1, format!("could not ask: {error}")))?
            }
            _ => Some(DEFAULT),
        };
    match answer {
        Some(time) => {
            turn_on(ctx, time)?;
            println!(
                "Updating this machine daily at {time}; change it with dots auto-update HH:MM or off."
            );
        }
        None => {
            let mut config = local(ctx)?;
            set(&mut config.document, &DECLINED, "off".into())?;
            config.make_private();
            config.install()?;
            println!("Automatic updates are off; turn them on with dots auto-update HH:MM.");
        }
    }
    Ok(())
}

/// Turn daily updates on for a new installation, unless that was already
/// decided. Never fails the installation.
pub(crate) fn offer(ctx: &Ctx) {
    if let Err(error) = try_offer(ctx) {
        eprintln!("dots: warning: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(text: &str) -> Option<Time> {
        text.parse().ok()
    }

    #[test]
    fn time_is_strict_24_hour_hours_and_minutes() {
        for (text, parsed) in [("00:00", (0, 0)), ("06:00", (6, 0)), ("23:59", (23, 59))] {
            let (hour, minute) = parsed;
            assert_eq!(time(text), Some(Time { hour, minute }), "{text}");
            assert_eq!(time(text).unwrap().to_string(), text);
        }
        for text in [
            "",
            "6:00",
            "06:0",
            "24:00",
            "12:60",
            "0600",
            "06:00:00",
            " 06:00",
            "06:00 ",
            "+6:00",
            "-1:00",
            "06.00",
            "٠٦:٠٠",
            "off",
        ] {
            assert_eq!(time(text), None, "{text:?}");
        }
    }

    fn job() -> Job {
        Job {
            program: r#"/home/a b/100%/$x/"q"\dots"#.into(),
            environment: vec![("PATH", "/a b:/100%/$y".into())],
        }
    }

    #[test]
    fn launchd_declaration_keeps_paths_literal() {
        let document = isolated(
            Platform::Launchd,
            &scheduled(Platform::Launchd, Time { hour: 7, minute: 5 }, &job()),
        )
        .unwrap();
        let text = document.to_string();
        assert!(
            text.starts_with("[bootstrap.macos.launchd.agents.dots-up]\n"),
            "{text}"
        );
        let entry = find(&document, &["bootstrap", "macos", "launchd", "agents", JOB]).unwrap();
        assert_eq!(entry["program"].as_str(), Some(job().program.as_str()));
        assert_eq!(
            entry["args"].as_array().unwrap().to_string().trim(),
            r#"["up", "--plain"]"#
        );
        assert_eq!(entry["environment"]["PATH"].as_str(), Some("/a b:/100%/$y"));
        assert_eq!(
            declared_time(Platform::Launchd, entry),
            Some(Time { hour: 7, minute: 5 })
        );
    }

    #[test]
    fn systemd_declaration_escapes_specifiers_and_keeps_dollars() {
        let document = isolated(
            Platform::Systemd,
            &scheduled(Platform::Systemd, Time { hour: 7, minute: 5 }, &job()),
        )
        .unwrap();
        let unit = |name| find(&document, &["bootstrap", "linux", "systemd", "units", name]);
        let service = unit(JOB).unwrap();
        assert_eq!(service["type"].as_str(), Some("oneshot"));
        assert_eq!(
            service["exec_start"].as_str(),
            Some(r#":"/home/a b/100%%/$x/\"q\"\\dots" up --plain"#)
        );
        assert_eq!(service["start"].as_bool(), Some(false));
        assert!(service["wanted_by"].as_array().unwrap().is_empty());
        assert_eq!(
            service["environment"]["PATH"].as_str(),
            Some("/a b:/100%%/$y")
        );
        let timer = unit(TIMER).unwrap();
        assert_eq!(timer["unit"].as_str(), Some(JOB));
        assert_eq!(timer["on_calendar"].as_str(), Some("*-*-* 07:05:00"));
        assert_eq!(timer["persistent"].as_bool(), Some(true));
        assert_eq!(
            declared_time(Platform::Systemd, timer),
            Some(Time { hour: 7, minute: 5 })
        );
    }

    #[test]
    fn rewriting_replaces_the_job_and_leaves_other_settings() {
        for platform in [Platform::Launchd, Platform::Systemd] {
            let original = "# mine\n[env]\nSETUP_PROFILE = \"a\"\n";
            let mut document: DocumentMut = original.parse().unwrap();
            let first = scheduled(platform, DEFAULT, &job());
            write(&mut document, platform, &first).unwrap();
            let once = document.to_string();
            write(&mut document, platform, &first).unwrap();
            assert_eq!(document.to_string(), once);
            write(&mut document, platform, &disabled(platform)).unwrap();
            assert!(!document.to_string().contains("exec_start"), "{document}");
            assert!(!document.to_string().contains("program"), "{document}");
            write(&mut document, platform, &Vec::new()).unwrap();
            assert_eq!(document.to_string(), original);
        }
    }

    #[test]
    fn homebrew_runs_the_link_that_survives_upgrades() {
        assert_eq!(
            homebrew_link(Path::new("/opt/homebrew/Cellar/dots/0.6.0/bin/dots")),
            Path::new("/opt/homebrew/bin/dots")
        );
    }

    #[test]
    fn only_a_reachable_loaded_job_counts() {
        let launchd = |json: &str| verify(Platform::Launchd, &serde_json::from_str(json).unwrap());
        let agents = |state: &str| {
            format!(
                r#"{{"launchd":{{"available":true,"agents":[
                    {{"name":"other","state":"missing"}},
                    {{"name":"dots-up","state":"{state}"}}]}}}}"#
            )
        };
        assert_eq!(launchd(&agents("loaded")), Ok(()));
        assert_eq!(
            launchd(&agents("differs")),
            Err("an older version is installed".to_owned())
        );
        assert!(launchd(r#"{"launchd":{"available":true,"agents":[]}}"#).is_err());
        assert!(launchd("{}").is_err());
        let systemd = |json: &str| verify(Platform::Systemd, &serde_json::from_str(json).unwrap());
        assert_eq!(
            systemd(r#"{"systemd":{"available":false,"reason":"no manager"}}"#),
            Err("no manager".to_owned())
        );
        // The service without its timer never runs.
        assert_eq!(
            systemd(
                r#"{"systemd":{"available":true,"units":[
                    {"name":"dots-up","desired":true},
                    {"name":"dots-up-timer","desired":false,"state":"missing"}]}}"#
            ),
            Err("it is missing".to_owned())
        );
    }

    #[test]
    fn only_files_written_for_dots_up_are_ours() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("job");
        for (program, expected) in [("/x/dots", true), ("/x/backup", false)] {
            let agent = format!(
                r#"<plist version="1.0"><dict><key>ProgramArguments</key><array>
                <string>{program}</string><string>up</string><string>--plain</string>
                </array></dict></plist>"#
            );
            std::fs::write(&file, agent).unwrap();
            assert_eq!(ours(Platform::Launchd, &file), expected, "{program}");
        }
        for (platform, text, expected) in [
            (Platform::Launchd, "<string>/x/backup</string>", false),
            (
                Platform::Systemd,
                "[Service]\nExecStart=:\"/x/dots\" up --plain\n",
                true,
            ),
            (
                Platform::Systemd,
                "[Timer]\nUnit=dev.mise.dots-up.service\n",
                true,
            ),
            (
                Platform::Systemd,
                "[Service]\nExecStart=:\"/x/backup\" up --plain\n",
                false,
            ),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(ours(platform, &file), expected, "{text}");
        }
    }
}
