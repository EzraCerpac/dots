use std::collections::{HashMap, hash_map::Entry};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use super::{Cwd, HOOK_ENV, is_executable, stage_argv};
use crate::config::selection::{self, Selection};
use crate::run::Run;
use crate::{Ctx, Env, Fail};

#[cfg(test)]
mod tests;

/// mise answers from local files in well under a second.
const SLOW_ANSWER: Duration = Duration::from_secs(3);

pub struct Mise<'a> {
    ctx: &'a Ctx,
    binary: PathBuf,
    selected: Selection,
    tool_filter: OnceLock<(&'static str, String)>,
    waited: AtomicBool,
}

impl<'a> Mise<'a> {
    pub fn new(ctx: &'a Ctx) -> Result<Self, Fail> {
        let selected = selection::read(&ctx.root, &ctx.env)?;
        Self::with_selection(ctx, selected)
    }

    pub fn with_selection(ctx: &'a Ctx, selected: Selection) -> Result<Self, Fail> {
        Self::prepare(ctx, selected, None)
    }

    pub(crate) fn new_in_run(run: &Run<'a>) -> Result<Self, Fail> {
        let ctx = run.ctx();
        let selected = selection::read(&ctx.root, &ctx.env)?;
        Self::with_selection_in_run(run, selected)
    }

    pub(crate) fn with_selection_in_run(run: &Run<'a>, selected: Selection) -> Result<Self, Fail> {
        Self::prepare(run.ctx(), selected, Some(run))
    }

    fn prepare(ctx: &'a Ctx, selected: Selection, run: Option<&Run<'_>>) -> Result<Self, Fail> {
        let binary = require_mise_with(&ctx.env, run)?;
        Ok(Self {
            ctx,
            binary,
            selected,
            tool_filter: OnceLock::new(),
            waited: AtomicBool::new(false),
        })
    }

    /// The same mise with its own tool filter, which starts empty.
    pub(crate) fn unfiltered(&self) -> Self {
        Self {
            ctx: self.ctx,
            binary: self.binary.clone(),
            selected: self.selected.clone(),
            tool_filter: OnceLock::new(),
            waited: AtomicBool::new(false),
        }
    }

    /// Set the tool setting for [`Self::filter_tools`] to apply.
    pub(crate) fn set_tool_filter(&self, filter: (&'static str, String)) {
        let _ = self.tool_filter.set(filter);
    }

    pub(crate) fn filter_tools(&self, command: &mut Command) {
        if let Some((name, value)) = self.tool_filter.get() {
            command.env(name, value);
        }
    }

    /// Ask `mise which`, noting an answer that probably waited for the network.
    pub(crate) fn probe_which(&self, run: &Run<'_>, mut command: Command) -> io::Result<Output> {
        self.filter_tools(&mut command);
        let started = Instant::now();
        let result = run.probe(command);
        if started.elapsed() >= SLOW_ANSWER {
            self.waited.store(true, Ordering::Relaxed);
        }
        result
    }

    /// Whether `mise which` was slow since the last time this was asked.
    pub(crate) fn take_waited(&self) -> bool {
        self.waited.swap(false, Ordering::Relaxed)
    }

    pub fn command<I, S>(&self, args: I) -> Result<Command, Fail>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command_for(false, None, args, Ok)
    }

    pub(crate) fn command_active<I, S>(&self, args: I) -> Result<Command, Fail>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command_for(true, None, args, Ok)
    }

    /// Use the active selectors and supervise native preparation probes.
    pub fn command_in_run<I, S>(&self, run: &Run<'_>, args: I) -> Result<Command, Fail>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command_in_run_with(run, args, Ok)
    }

    /// Configure the native command before mise's configured Ruby is exposed.
    pub(crate) fn command_in_run_with<I, S>(
        &self,
        run: &Run<'_>,
        args: I,
        configure: impl FnOnce(Command) -> Result<Command, Fail>,
    ) -> Result<Command, Fail>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command_for(true, Some(run), args, configure)
    }

    fn command_for<I, S>(
        &self,
        active: bool,
        run: Option<&Run<'_>>,
        args: I,
        configure: impl FnOnce(Command) -> Result<Command, Fail>,
    ) -> Result<Command, Fail>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let check_cancelled = || {
            if run.is_some_and(Run::cancelled) {
                return Err(Fail::new(1, "mise command preparation was cancelled"));
            }
            Ok(())
        };
        check_cancelled()?;
        let args: Vec<S> = args.into_iter().collect();
        let mut command = configure(self.raw_command()?)?;
        if active {
            command.env("MISE_ENV", self.selected.active_environments());
        }
        #[cfg(target_os = "macos")]
        if matches!(args.as_slice(), [command, sub, ..] if command.as_ref() == "bootstrap"
            && matches!(sub.as_ref().to_str(), Some("status" | "packages")))
        {
            self.expose_ruby(&mut command, run)?;
        }
        check_cancelled()?;
        command.args(args);
        Ok(command)
    }

    pub fn json<I, S>(&self, args: I) -> Result<Value, Fail>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = self
            .command_active(args)?
            .output()
            .map_err(|error| Fail::new(1, format!("could not run mise: {error}")))?;
        if !output.status.success() {
            return Err(Fail::new(
                1,
                format!("mise query failed ({})", output.status),
            ));
        }
        serde_json::from_slice(&output.stdout)
            .map_err(|error| Fail::new(1, format!("mise returned invalid JSON: {error}")))
    }

    pub fn exec<I, S>(&self, program: impl AsRef<OsStr>, args: I) -> Result<Command, Fail>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.exec_with_env(program, args, |_| Ok(()))
    }

    /// Configure a dots-owned child after mise applies its environment. The
    /// callback may also attach an inherited descriptor to the launcher.
    pub fn exec_with_env<I, S>(
        &self,
        program: impl AsRef<OsStr>,
        args: I,
        configure: impl FnOnce(&mut Command) -> Result<(), Fail>,
    ) -> Result<Command, Fail>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = self.raw_command()?;
        configure(&mut command)?;
        command
            .env("DOTS_ROOT", self.ctx.root.path())
            .env(
                "DOTS_PROFILE",
                self.selected.profile.as_deref().unwrap_or_default(),
            )
            .env_remove("DOTS_HOME")
            .env_remove("DOTS_STAGES");
        let bin = self
            .ctx
            .root
            .child_bin
            .get()
            .and_then(|bin| bin.as_ref().ok())
            .expect("prepared child PATH")
            .path();
        let filename = stage_argv(bin, &command, program.as_ref(), args)?;
        for key in HOOK_ENV {
            command.env_remove(key);
        }
        command
            .env("MISE_ENV", self.selected.active_environments())
            .args(["exec", "--"])
            .arg(bin.join("dots"))
            .arg("__exec")
            .arg(filename);
        Ok(command)
    }

    fn raw_command(&self) -> Result<Command, Fail> {
        let profile = self.selected.profile.as_deref().unwrap_or_default();
        let mut command =
            self.ctx
                .command_with_profile(&self.binary, Cwd::Root, profile.as_ref())?;
        command
            .env("MISE_CONFIG_DIR", self.ctx.root.path())
            .env("MISE_ENV", self.selected.environments())
            .env("MISE_AUTO_INSTALL", "0")
            .env("MISE_EXEC_AUTO_INSTALL", "0");
        Ok(command)
    }

    #[cfg(target_os = "macos")]
    fn expose_ruby(&self, command: &mut Command, run: Option<&Run<'_>>) -> Result<(), Fail> {
        let mut probe = self.raw_command()?;
        if let Some((_, Some(selected))) = command.get_envs().find(|(key, _)| *key == "MISE_ENV") {
            probe.env("MISE_ENV", selected);
        }
        probe.args(["which", "ruby"]);
        let result = match run {
            Some(run) => {
                probe.env("MISE_SELF_UPDATE_AUTO", "false");
                self.probe_which(run, probe)
            }
            None => probe.output(),
        };
        let Ok(output) = result else {
            return Ok(());
        };
        let ruby = PathBuf::from(OsStr::from_bytes(
            output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout),
        ));
        if !output.status.success() || !ruby.is_absolute() || !is_executable(&ruby) {
            return Ok(());
        }
        let Some(bin) = ruby.parent() else {
            return Ok(());
        };
        let original = command
            .get_envs()
            .find_map(|(key, value)| (key == "PATH").then_some(value).flatten());
        let mut paths = original.into_iter().flat_map(std::env::split_paths);
        let result = std::env::join_paths(
            paths
                .next()
                .into_iter()
                .chain([bin.to_path_buf()])
                .chain(paths),
        )
        .map_err(|error| Fail::new(1, format!("could not expose mise Ruby on PATH: {error}")))?;
        command.env("PATH", result);
        Ok(())
    }
}

fn on_path(env: &Env, name: &str) -> impl Iterator<Item = PathBuf> {
    env.get("PATH")
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(move |dir| env.cwd().join(dir).join(name))
        .filter(|path| is_executable(path))
}

/// Find a tool on `PATH` that runs without mise.
pub(crate) fn direct_tool_path(env: &Env, name: &str) -> Option<PathBuf> {
    let mise = mise_binary(env)
        .ok()
        .and_then(|mise| mise.canonicalize().ok());
    on_path(env, name).find(|path| {
        // A shim may belong to another mise than the one dots selects.
        path.canonicalize()
            .is_ok_and(|target| Some(&target) != mise.as_ref() && !target.ends_with("mise"))
    })
}

pub(crate) fn tool_path(
    env: &Env,
    name: &str,
    install: bool,
    mut mise: impl FnMut(&[&str]) -> Option<Vec<u8>>,
) -> PathBuf {
    let on_path = on_path(env, name).next();
    if let Some(path) = &on_path {
        // A native shim would select a tool in the caller's directory.
        let mise_shim = path.is_symlink()
            && path.canonicalize().ok().is_some_and(|target| {
                mise_binary(env)
                    .ok()
                    .and_then(|mise| mise.canonicalize().ok())
                    == Some(target)
            });
        if !mise_shim {
            return path.clone();
        }
    }
    let which = |bytes: Vec<u8>| {
        let path = PathBuf::from(OsStr::from_bytes(
            bytes.strip_suffix(b"\n").unwrap_or(&bytes),
        ));
        (path.is_absolute() && is_executable(&path)).then_some(path)
    };
    if let Some(path) = mise(&["which", name]).and_then(which) {
        return path;
    }
    let tool = if name == "age-keygen" { "age" } else { name };
    if install
        && mise(&["tool", "--json", tool])
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|info| info["config_source"].is_object())
        && mise(&["install", tool]).is_some()
        && let Some(path) = mise(&["which", name]).and_then(which)
    {
        return path;
    }
    on_path.unwrap_or_else(|| PathBuf::from(name))
}

pub(crate) fn mise_binary(env: &Env) -> Result<PathBuf, Fail> {
    if let Some(path) = env.get("DOTS_MISE_BIN") {
        let binary = env.cwd().join(path);
        if is_executable(&binary) {
            return Ok(binary);
        }
        return Err(Fail::usage(format!(
            "DOTS_MISE_BIN is not executable: {}",
            Path::new(path).display()
        )));
    }
    if let Some(home) = env.home() {
        let binary = env.cwd().join(home).join(".local/bin/mise");
        if is_executable(&binary) {
            return Ok(binary);
        }
    }
    env.get("PATH")
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|path| env.cwd().join(path).join("mise"))
        .find(|path| is_executable(path))
        .ok_or_else(|| {
            Fail::usage("mise not found; install it from https://mise.jdx.dev or set DOTS_MISE_BIN")
        })
}

const MINIMUM_MISE: &str = env!("DOTS_MINIMUM_MISE");

#[derive(Eq, Hash, PartialEq)]
struct MiseFile {
    device: u64,
    inode: u64,
    changed: (i64, i64),
}

// Cache the too-old version, or the absence of one, across all Mise instances.
static VERSION_CHECKS: LazyLock<Mutex<HashMap<MiseFile, Option<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn version_number(version: &str) -> Option<([u32; 3], bool)> {
    if !version
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(&byte))
    {
        return None;
    }
    let version = version.strip_prefix('v').unwrap_or(version);
    let version = version.split('+').next()?;
    let (number, stable) = version
        .split_once('-')
        .map_or((version, true), |(number, _)| (number, false));
    let mut fields = number.split('.');
    let parts = [
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
    ];
    fields.next().is_none().then_some((parts, stable))
}

fn reported_version(stdout: &str) -> Option<&str> {
    let mut words = stdout.split_whitespace();
    match words.next()? {
        "mise" => words.next(),
        version => Some(version),
    }
}

pub(crate) fn require_mise(env: &Env) -> Result<PathBuf, Fail> {
    require_mise_with(env, None)
}

fn version_key(binary: &Path) -> Result<MiseFile, Fail> {
    let metadata = binary.metadata().map_err(|error| {
        Fail::usage(format!(
            "could not inspect mise executable {binary:?}: {error}"
        ))
    })?;
    // Follow symlinks, but recheck a replacement or in-place update.
    Ok(MiseFile {
        device: metadata.dev(),
        inode: metadata.ino(),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    })
}

// Status also displays the version. Run its normal, profile-free program
// probe once and let the minimum-version check reuse that observation.
pub(crate) fn mise_version(run: &Run<'_>) -> Result<Output, Fail> {
    let ctx = run.ctx();
    let binary = mise_binary(&ctx.env)?;
    let file = version_key(&binary)?;
    let mut command = ctx
        .command_with_profile(&binary, Cwd::Caller, "".as_ref())
        .map_err(|error| Fail::usage(error.diagnostic))?;
    command.env_remove("MISE_LOG_FILE").arg("--version");
    let output = run
        .probe(command)
        .map_err(|_| Fail::usage("could not run mise --version"))?;
    if output.status.success() && !run.cancelled() {
        VERSION_CHECKS
            .lock()
            .expect("mise version cache poisoned")
            .insert(file, old_version(&output));
    }
    Ok(output)
}

fn require_mise_with(env: &Env, run: Option<&Run<'_>>) -> Result<PathBuf, Fail> {
    let binary = mise_binary(env)?;
    let file = version_key(&binary)?;
    let mut checks = VERSION_CHECKS.lock().expect("mise version cache poisoned");
    let old_version = match checks.entry(file) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(probe_old_version(&binary, env, run)?),
    };
    if let Some(found) = old_version {
        // This also works with an older package-managed mise still on PATH.
        let select = if env.get("DOTS_MISE_BIN").is_some() {
            " && unset DOTS_MISE_BIN"
        } else {
            ""
        };
        return Err(Fail::usage(format!(
            "mise {found} is too old (executable {binary:?}, requires {MINIMUM_MISE} or newer); update with `curl -fsSL https://mise.run | MISE_VERSION=v{MINIMUM_MISE} MISE_INSTALL_PATH=\"$HOME/.local/bin/mise\" sh{select}`."
        )));
    }
    Ok(binary)
}

fn probe_old_version(
    binary: &Path,
    env: &Env,
    run: Option<&Run<'_>>,
) -> Result<Option<String>, Fail> {
    let mut command = Command::new(binary);
    command
        .current_dir(env.cwd())
        .env_clear()
        .envs(&env.vars)
        .env_remove("MISE_LOG_FILE")
        .env("MISE_OFFLINE", "1")
        .env("MISE_SELF_UPDATE_AUTO", "0")
        .arg("--version");
    let output = match run {
        Some(run) => run.probe(command),
        None => command.stdin(Stdio::null()).output(),
    };
    if run.is_some_and(Run::cancelled) {
        return Err(Fail::new(130, "mise version check was cancelled"));
    }
    Ok(output.as_ref().ok().and_then(old_version))
}

fn old_version(output: &Output) -> Option<String> {
    if output.status.success()
        && let Ok(stdout) = std::str::from_utf8(&output.stdout)
        && let Some(found) = reported_version(stdout)
        && let Some(version) = version_number(found)
        && version < version_number(MINIMUM_MISE).expect("valid minimum_mise in install.sh")
    {
        return Some(found.to_owned());
    }
    None
}

pub(crate) fn quiet_probe(binary: &Path, root: &Path, scratch: &Path, env: &Env) -> Command {
    let mut command = Command::new(binary);
    command
        .arg("--quiet")
        .arg("-C")
        .arg(root)
        .current_dir(root)
        .env_clear()
        .envs(&env.vars)
        .env_remove("MISE_ENV")
        .env_remove("MISE_LOG_FILE")
        .env("MISE_CONFIG_DIR", root)
        .env("MISE_CACHE_DIR", scratch.join("cache"))
        .env("MISE_STATE_DIR", scratch.join("state"))
        .env("MISE_TMP_DIR", scratch.join("tmp"))
        .env("MISE_OFFLINE", "1")
        .env("MISE_SAFE", "1")
        .env("MISE_NO_ENV", "1")
        .env("MISE_NO_HOOKS", "1")
        .env("MISE_AUTO_INSTALL", "0")
        .env("MISE_EXEC_AUTO_INSTALL", "0")
        .env("MISE_AUTO_UPDATE", "0")
        .env("MISE_HISTORY_ENABLED", "0");
    command
}

pub(crate) fn config_paths(mut command: Command, limit: Duration) -> Result<Vec<PathBuf>, Fail> {
    const MAX_OUTPUT: u64 = 2 << 20;

    let failure = |error: &dyn std::fmt::Display| {
        Fail::usage(format!("could not list active mise configuration: {error}"))
    };
    let mut output = tempfile::tempfile().map_err(|e| failure(&e))?;
    let stdout = output.try_clone().map_err(|e| failure(&e))?;
    let mut child = command
        .args(["config", "ls", "--json"])
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| failure(&e))?;
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(10)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return match result {
                    Ok(_) => Err(failure(&"mise timed out")),
                    Err(error) => Err(failure(&error)),
                };
            }
        }
    };
    if !status.success() {
        return Err(failure(&status));
    }
    output.rewind().map_err(|e| failure(&e))?;
    let mut bytes = Vec::new();
    output
        .take(MAX_OUTPUT + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| failure(&e))?;
    if bytes.len() as u64 > MAX_OUTPUT {
        return Err(failure(&"mise returned too many paths"));
    }
    #[derive(Deserialize)]
    struct Entry {
        path: PathBuf,
    }
    let list: Vec<Entry> = serde_json::from_slice(&bytes).map_err(|e| failure(&e))?;
    Ok(list.into_iter().map(|entry| entry.path).collect())
}

pub(crate) fn validate_selection(
    env: &Env,
    early: &File,
    local: &File,
    profile: &str,
    host: &str,
) -> Result<(), Fail> {
    let mise = require_mise(env)?;
    let scratch = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|error| Fail::new(1, format!("could not stage mise validation: {error}")))?;
    let scratch_path = scratch.path().canonicalize().map_err(|error| {
        Fail::new(
            1,
            format!("could not locate mise validation directory: {error}"),
        )
    })?;
    let root = scratch_path.join("config");
    let profile_path = root.join(format!("config.{profile}.toml"));
    let host_path = root.join(format!("config.{host}.toml"));
    let local_path = root.join("config.local.toml");
    let early_path = root.join("miserc.toml");
    let stage = || -> std::io::Result<()> {
        fs::create_dir(&root)?;
        fs::write(&profile_path, "")?;
        fs::write(&host_path, "")?;
        for (source, target) in [(early, &early_path), (local, &local_path)] {
            let mut source = source.try_clone()?;
            source.rewind()?;
            let mut staged = File::options()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(target)?;
            std::io::copy(&mut source, &mut staged)?;
        }
        Ok(())
    };
    stage().map_err(|error| Fail::new(1, format!("could not stage mise validation: {error}")))?;
    let mut staged_env = Env {
        vars: env.vars.clone(),
        cwd: root.clone(),
    };
    staged_env.vars.retain(|key, _| {
        let key = key.as_encoded_bytes();
        !key.starts_with(b"MISE_") && !key.starts_with(b"__MISE_")
    });
    let mut command = quiet_probe(&mise, &root, &scratch_path, &staged_env);
    command
        .env("HOME", &scratch_path)
        .env("TMPDIR", &scratch_path)
        .env("XDG_CONFIG_HOME", scratch_path.join("xdg-config"))
        .env("XDG_DATA_HOME", scratch_path.join("xdg-data"))
        .env("XDG_STATE_HOME", scratch_path.join("xdg-state"))
        .env("XDG_CACHE_HOME", scratch_path.join("xdg-cache"))
        .env("CODEX_HOME", scratch_path.join(".codex"))
        .env("CLAUDE_CONFIG_DIR", scratch_path.join(".claude"))
        .env("MISE_SYSTEM_CONFIG_DIR", scratch_path.join("system/config"))
        .env("MISE_SYSTEM_DATA_DIR", scratch_path.join("system/data"))
        .env(
            "MISE_SYSTEM_PLUGINS_DIRS",
            scratch_path.join("system/data/plugins"),
        )
        .env(
            "MISE_SYSTEM_INSTALLS_DIR",
            scratch_path.join("system/data/installs"),
        )
        .env(
            "MISE_SYSTEM_SHIMS_DIR",
            scratch_path.join("system/data/shims"),
        )
        .env("MISE_DATA_DIR", scratch_path.join("data"))
        .env("MISE_INSTALLS_DIR", scratch_path.join("data/installs"))
        .env("MISE_INSTALL_STORE_DIR", scratch_path.join("data/store"))
        .env("MISE_PLUGINS_DIR", scratch_path.join("data/plugins"))
        .env("MISE_DOWNLOADS_DIR", scratch_path.join("data/downloads"))
        .env("MISE_SHIMS_DIR", scratch_path.join("data/shims"))
        .env("MISE_CEILING_PATHS", &scratch_path)
        .env("MISE_TRUSTED_CONFIG_PATHS", &root);
    let active = config_paths(command, Duration::from_secs(10)).map_err(|error| {
        Fail::usage(format!(
            "mise rejected staged miserc.toml or config.local.toml: {error}"
        ))
    })?;
    if ![&profile_path, &host_path, &local_path]
        .iter()
        .all(|path| active.contains(path))
    {
        return Err(Fail::usage(
            "mise did not load the staged profile, machine ID and config.local.toml",
        ));
    }
    Ok(())
}
