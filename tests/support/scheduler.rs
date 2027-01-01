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
case "$*" in
    # Reading may use the whole configuration.
    *' status --json') ;;
    *)
        [ -n "${MISE_GLOBAL_CONFIG_FILE:-}" ] || exit 95
        # These would load other configuration beside the job.
        [ -z "${MISE_CD+x}${MISE_OVERRIDE_CONFIG_FILENAMES+x}" ] || exit 96
        printf '%s\n' "$*" >> "$HOME/native-calls" ;;
esac
agent=$HOME/Library/LaunchAgents/dev.mise.dots-up.plist
units=$HOME/.config/systemd/user
available=true
[ ! -e "$HOME/unavailable" ] || available=false
state=loaded desired=true
if [ -e "$HOME/differs" ]; then
    state=differs desired=false
elif [ ! -e "$agent" ] && [ ! -e "$units/dev.mise.dots-up-timer.timer" ]; then
    state=missing desired=false
fi
case "$*" in
    'bootstrap macos launchd-agents apply --yes'|'bootstrap linux systemd-units apply --yes')
        cp "$MISE_GLOBAL_CONFIG_FILE" "$HOME/applied.toml"
        $available || exit 0
        if grep -q 'state = "absent"' "$MISE_GLOBAL_CONFIG_FILE"; then
            [ ! -e "$HOME/stuck" ] || exit 0
            rm -f "$units/dev.mise.dots-up.service" "$units/dev.mise.dots-up-timer.timer"
        elif [ "$2" = macos ]; then
            mkdir -p "${agent%/*}"
            printf '%s\n' '<plist version="1.0"><dict><key>ProgramArguments</key><array><string>/bin/dots</string><string>up</string><string>--plain</string></array></dict></plist>' > "$agent"
        else
            mkdir -p "$units"
            echo 'ExecStart=:"/bin/dots" up --plain' > "$units/dev.mise.dots-up.service"
            echo 'Unit=dev.mise.dots-up.service' > "$units/dev.mise.dots-up-timer.timer"
        fi ;;
    'bootstrap macos launchd-agents status --json')
        printf '{"launchd":{"available":%s,"reason":"no login session","agents":[{"name":"dots-up","state":"%s"}]}}\n' $available $state ;;
    'bootstrap linux systemd-units status --json')
        printf '{"systemd":{"available":%s,"reason":"no login session","units":[{"name":"dots-up","state":"%s","desired":%s},{"name":"dots-up-timer","state":"%s","desired":%s}]}}\n' $available $state $desired $state $desired ;;
    'bootstrap services remove dots-up') [ -e "$HOME/stuck" ] || rm -f "$agent" ;;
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
