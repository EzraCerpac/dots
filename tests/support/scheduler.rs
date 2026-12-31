//! A mise that fakes the launchd and systemd steps, so that no test can load a
//! real job. Everything else reaches the real mise on `PATH`.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::support::{FixtureCommand, World};

const MISE: &str = r#"#!/bin/sh
set -eu
case "$*" in
    'bootstrap packages '*|'bootstrap dotfiles '*) exec "$SCHEDULER_REAL_MISE" "$@" ;;
    bootstrap*) ;;
    *) exec "$SCHEDULER_REAL_MISE" "$@" ;;
esac
[ -n "${MISE_GLOBAL_CONFIG_FILE:-}" ] || exit 95
printf '%s\n' "$*" >> "$HOME/native-calls"
agent=$HOME/Library/LaunchAgents/dev.mise.dots-up.plist
units=$HOME/.config/systemd/user
available=true
[ ! -e "$HOME/unavailable" ] || available=false
case "$*" in
    'bootstrap macos launchd-agents apply --yes'|'bootstrap linux systemd-units apply --yes')
        cp "$MISE_GLOBAL_CONFIG_FILE" "$HOME/applied.toml"
        $available || exit 0
        if grep -q 'state = "absent"' "$MISE_GLOBAL_CONFIG_FILE"; then
            rm -f "$units/dev.mise.dots-up.service" "$units/dev.mise.dots-up-timer.timer"
        elif [ "$2" = macos ]; then
            mkdir -p "${agent%/*}"; : > "$agent"
        else
            mkdir -p "$units"
            : > "$units/dev.mise.dots-up.service"
            : > "$units/dev.mise.dots-up-timer.timer"
        fi ;;
    'bootstrap macos launchd-agents status --json')
        printf '{"launchd":{"available":%s,"reason":"no login session","agents":[{"state":"loaded"}]}}\n' $available ;;
    'bootstrap linux systemd-units status --json')
        printf '{"systemd":{"available":%s,"reason":"no login session","units":[{"desired":true}]}}\n' $available ;;
    'bootstrap services remove dots-up') rm -f "$agent" ;;
    *) exit 97 ;;
esac
"#;

/// The directory to put first on `PATH`, holding the fake and loud service managers.
pub fn bin(world: &World) -> PathBuf {
    let bin = world.base().join("scheduler");
    if !bin.exists() {
        fs::create_dir(&bin).unwrap();
        for (name, body) in [
            ("mise", MISE),
            ("launchctl", "#!/bin/sh\nexit 99\n"),
            ("systemctl", "#!/bin/sh\nexit 99\n"),
            ("gh", "#!/bin/sh\nexit 1\n"),
        ] {
            let path = bin.join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    bin
}

pub fn schedule_with(world: &World, command: &mut FixtureCommand<'_>) {
    let bin = bin(world);
    let path = env::var_os("PATH").unwrap();
    let real = env::split_paths(&path)
        .map(|dir| dir.join("mise"))
        .find(|path| path.is_absolute() && path.is_file())
        .expect("mise executable on PATH");
    command
        .env(
            "PATH",
            env::join_paths(std::iter::once(bin.clone()).chain(env::split_paths(&path))).unwrap(),
        )
        .env("DOTS_MISE_BIN", bin.join("mise"))
        .env("SCHEDULER_REAL_MISE", real);
}

pub fn native_calls(world: &World) -> String {
    fs::read_to_string(world.home().join("native-calls")).unwrap_or_default()
}

/// The scheduled time that `file` declares for this platform, as `HH:MM`.
pub fn declared_time(file: &Path) -> Option<String> {
    let config: toml_edit::DocumentMut = fs::read_to_string(file).ok()?.parse().ok()?;
    let bootstrap = config.get("bootstrap")?;
    if cfg!(target_os = "macos") {
        let at = bootstrap
            .get("macos")?
            .get("launchd")?
            .get("agents")?
            .get("dots-up")?
            .get("start_calendar_interval")?;
        Some(format!(
            "{:02}:{:02}",
            at.get("hour")?.as_integer()?,
            at.get("minute")?.as_integer()?
        ))
    } else {
        let timer = bootstrap
            .get("linux")?
            .get("systemd")?
            .get("units")?
            .get("dots-up-timer")?;
        let at = timer.get("on_calendar")?.as_str()?;
        Some(at.strip_prefix("*-*-* ")?.strip_suffix(":00")?.to_owned())
    }
}
