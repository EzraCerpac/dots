mod support;

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use support::{FixtureCommand, World};

const TOKEN: &str = "fixture/tools/widget";
const CASK: &str = "widget";
const QUALIFIED_CASK: &str = "fixture/apps/widget";
const RECIPE: &str = r#"#!/bin/sh
if [ "$1" = --prefix ]; then
    printf '/opt/homebrew\n'
    if [ "${CAPTURE_CHILD:-}" = 1 ]; then
        printf '%s\n' "$DOTS_ROOT" "${MISE_ENV-unset}" > "$FIXTURE/child-environment"
        /bin/cat "$(command -v dots)" > "$FIXTURE/child-dots"
    fi
    exit 0
fi
[ "$HOMEBREW_NO_AUTO_UPDATE:$HOMEBREW_NO_AUTOREMOVE:$HOMEBREW_NO_INSTALL_CLEANUP" = 1:1:1 ] || exit 70
printf '%s\n' "$*" >> "$FIXTURE/calls"
case "$1" in
    --cellar) printf '%s/Cellar\n' "$FIXTURE" ;;
    --caskroom) printf '%s/Caskroom\n' "$FIXTURE" ;;
    list)
        [ ! -f "$FIXTURE/broken" ] || exit 70
        if [ "$2" = --versions ]; then
            shift
            versions=1
        fi
        if [ "$2" = --cask ]; then
            [ "$3" = widget ] || exit 1
        fi
        [ -f "$FIXTURE/version" ] || exit 1
        if [ "${versions:-}" = 1 ]; then
            [ ! -f "$FIXTURE/unknown" ] || exit 1
            printf 'widget %s\n' "$(/bin/cat "$FIXTURE/version")"
        fi
        ;;
    outdated)
        if [ -f "$FIXTURE/latest-download-changed" ]; then
            case " $* " in
                *' --greedy '*|*' --greedy-latest '*) printf 'widget\n'; exit 1 ;;
            esac
        fi
        if [ -f "$FIXTURE/outdated" ]; then
            printf 'widget\n'
            exit 1
        fi
        [ ! -f "$FIXTURE/probe-fails" ] || exit 1
        ;;
    install|upgrade)
        [ "$HOMEBREW_NO_INSTALLED_DEPENDENTS_CHECK" = 1 ] || exit 71
        [ ! -f "$FIXTURE/fail" ] || exit 3
        version=1
        if [ "$1" = upgrade ]; then version=2; fi
        printf '%s' "$version" > "$FIXTURE/version"
        if [ "$2" = --formula ]; then
            directory="$FIXTURE/Cellar/widget/$version"
            tap=fixture/tools
        else
            directory="$FIXTURE/Caskroom/widget/.metadata"
            tap=fixture/apps
        fi
        /bin/mkdir -p "$directory"
        printf '{"source":{"tap":"%s","version":"%s"}}\n' "$tap" "$version" > "$directory/INSTALL_RECEIPT.json"
        ;;
    *) exit 70 ;;
esac
"#;

struct Fixture {
    world: World,
    directory: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let world = World::new();
        let directory = world.home().join("brew fixture");
        fs::create_dir(&directory).unwrap();
        executable(&directory.join("brew"), RECIPE);
        executable(
            &directory.join("pgrep"),
            r#"#!/bin/sh
[ "$#" = 3 ] && [ "$1" = -x ] && [ "$2" = -- ] && [ "$3" = 'Widget\.Helper' ] || exit 2
[ -f "$FIXTURE/running" ]
"#,
        );
        executable(
            &directory.join("sudo"),
            r#"#!/bin/sh
[ "$#" = 2 ] && [ "$1" = -n ] && [ "$2" = true ] && [ -f "$FIXTURE/admin" ]
"#,
        );
        Self { world, directory }
    }

    fn command(&self) -> FixtureCommand<'_> {
        let mut command = self.world.dots();
        command
            .arg("brew")
            .env(
                "PATH",
                env::join_paths([
                    self.directory.as_path(),
                    Path::new("/usr/bin"),
                    Path::new("/bin"),
                ])
                .unwrap(),
            )
            .env("FIXTURE", &self.directory)
            .env("DOTS_CHANGES", self.directory.join("changes"));
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn write(&self, file: &str, value: &str) {
        fs::write(self.directory.join(file), value).unwrap();
    }

    fn receipt(&self, directory: &Path, tap: &str, version: &str) {
        let directory = self.directory.join(directory);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("INSTALL_RECEIPT.json"),
            serde_json::json!({"source": {"tap": tap, "version": version}}).to_string(),
        )
        .unwrap();
    }

    fn formula_versions(&self, tap: &str, versions: &str) {
        self.write("version", versions);
        for version in versions.split_whitespace() {
            self.receipt(&Path::new("Cellar/widget").join(version), tap, version);
        }
    }

    fn cask_version(&self, tap: &str, version: &str) {
        self.write("version", version);
        self.receipt(Path::new("Caskroom/widget/.metadata"), tap, version);
    }

    fn remove(&self, file: &str) {
        fs::remove_file(self.directory.join(file)).unwrap();
    }

    fn read(&self, file: &str) -> String {
        match fs::read_to_string(self.directory.join(file)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => panic!("{file}: {error}"),
        }
    }
}

fn executable(path: &Path, source: &str) {
    fs::write(path, source).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn status(output: &Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
}

fn stdout(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).unwrap()
}

fn stderr(output: &Output) -> &str {
    std::str::from_utf8(&output.stderr).unwrap()
}

fn skipped(fixture: &Fixture, args: &[&str], token: &str) -> bool {
    if cfg!(target_os = "macos") {
        return false;
    }
    let output = fixture.run(args);
    status(&output, 4);
    assert!(stdout(&output).contains(&format!("{token} is macOS-only")));
    assert!(fixture.read("calls").is_empty());
    true
}

#[test]
fn new_brew_path() {
    let fixture = Fixture::new();
    executable(&fixture.directory.join("dots"), "#!/bin/sh\nexit 99\n");
    let empty = fixture.world.home().join("empty");
    fs::create_dir(&empty).unwrap();
    let mut command = fixture.command();
    let expected = command.get_program().to_owned();
    let output = command
        .arg("path")
        .env("PATH", &fixture.directory)
        .env("DOTS_ROOT", &empty)
        .env("MISE_ENV", "ignored")
        .env("CAPTURE_CHILD", "1")
        .output()
        .unwrap();
    status(&output, 0);
    assert_eq!(
        stdout(&output).trim_end(),
        fixture.directory.join("brew").to_str().unwrap()
    );
    assert_eq!(
        fixture.read("child-environment"),
        format!("{}\nunset\n", empty.display())
    );
    let child = fs::read(fixture.directory.join("child-dots"))
        .expect("Homebrew fixture did not capture dots on its PATH");
    assert!(
        child == fs::read(expected).unwrap(),
        "Homebrew child did not find the running dots executable first on PATH"
    );
}

#[test]
fn new_brew_version() {
    let fixture = Fixture::new();
    fixture.formula_versions("fixture/tools", "1.2_1");
    let output = fixture.run(&["version", "formula", TOKEN]);
    status(&output, 0);
    assert_eq!(stdout(&output), "1.2_1\n");
    fixture.cask_version("fixture/other", "3.1,245");
    status(&fixture.run(&["version", "cask", QUALIFIED_CASK]), 1);
    fixture.cask_version("fixture/apps", "3.1,245");
    for token in [CASK, QUALIFIED_CASK] {
        let output = fixture.run(&["version", "cask", token]);
        status(&output, 0);
        assert_eq!(stdout(&output), "3.1,245\n");
    }
    let calls = fixture.read("calls");
    assert!(!calls.contains(QUALIFIED_CASK), "{calls}");
    fixture.write("unknown", "");
    let output = fixture.run(&["version", "cask", CASK]);
    status(&output, 1);
    assert!(output.stdout.is_empty());
}

#[test]
fn new_brew_admin_available() {
    let fixture = Fixture::new();
    let output = fixture.run(&["admin-available"]);
    status(&output, i32::from(!nix::unistd::geteuid().is_root()));
    fixture.write("admin", "");
    status(&fixture.run(&["admin-available"]), 0);
}

#[test]
fn new_brew_defer_for_admin() {
    let fixture = Fixture::new();
    let output = fixture.run(&["defer-for-admin", CASK]);
    status(&output, 3);
    assert!(stdout(&output).contains("widget needs interactive administrator access"));
    assert!(stdout(&output).contains("sudo -v && dots up"));
    assert!(fixture.read("calls").is_empty());
}

#[test]
fn new_brew_record() {
    let fixture = Fixture::new();
    status(&fixture.run(&["record", "formula", TOKEN, "installed"]), 0);
    assert!(fixture.read("changes").is_empty());
    fixture.formula_versions("fixture/tools", "1");
    status(&fixture.run(&["record", "formula", TOKEN, "installed"]), 0);
    status(
        &fixture.run(&["record", "formula", TOKEN, "updated", "1"]),
        0,
    );
    status(&fixture.run(&["record", "formula", TOKEN, "updated"]), 0);
    assert_eq!(
        fixture.read("changes"),
        format!("brew-formula:{TOKEN}\tnot installed\t1\n")
    );
    fixture.formula_versions("fixture/tools", "2");
    fixture.write("unknown", "");
    status(
        &fixture.run(&["record", "formula", TOKEN, "updated", "1"]),
        0,
    );
    fixture.remove("unknown");
    status(
        &fixture.run(&["record", "formula", TOKEN, "updated", "1"]),
        0,
    );
    status(
        &fixture
            .command()
            .env_remove("DOTS_CHANGES")
            .args(["record", "formula", TOKEN, "installed"])
            .output()
            .unwrap(),
        0,
    );
    let formula_report =
        format!("brew-formula:{TOKEN}\tnot installed\t1\nbrew-formula:{TOKEN}\t1\t2\n");
    assert_eq!(fixture.read("changes"), formula_report);
    fixture.cask_version("fixture/other", "2");
    status(
        &fixture.run(&["record", "cask", QUALIFIED_CASK, "installed"]),
        0,
    );
    assert_eq!(fixture.read("changes"), formula_report);
    fixture.cask_version("fixture/apps", "2");
    status(
        &fixture.run(&["record", "cask", QUALIFIED_CASK, "updated", "1"]),
        0,
    );
    assert_eq!(
        fixture.read("changes"),
        format!("{formula_report}brew-cask:{QUALIFIED_CASK}\t1\t2\n"),
    );
}

#[test]
fn new_brew_update_cask() {
    let fixture = Fixture::new();
    let update = [
        "update-cask",
        "--auto-updates",
        "--admin",
        QUALIFIED_CASK,
        "Widget.Helper",
    ];
    if skipped(&fixture, &update, QUALIFIED_CASK) {
        return;
    }
    fixture.cask_version("fixture/other", "1");
    status(&fixture.run(&update), 1);
    assert!(!fixture.read("calls").contains("install "));
    fixture.remove("version");

    fixture.write("running", "");
    let output = fixture.run(&update);
    status(&output, 3);
    assert!(stdout(&output).contains("Widget.Helper is running"));
    assert!(!fixture.read("calls").contains("install "));
    fixture.remove("running");
    if !nix::unistd::geteuid().is_root() {
        let output = fixture.run(&update);
        status(&output, 3);
        assert!(stdout(&output).contains("sudo -v && dots up"));
        assert!(!fixture.read("calls").contains("install "));
    }
    fixture.write("admin", "");
    status(&fixture.run(&update), 0);
    fixture.write("outdated", "");
    fixture.write("running", "");
    let output = fixture.run(&[
        "update-cask",
        QUALIFIED_CASK,
        "Widget.Helper",
        "--install-only",
    ]);
    status(&output, 0);
    assert_eq!(
        stdout(&output),
        format!("Already installed: {QUALIFIED_CASK}\n")
    );
    assert!(!fixture.read("calls").contains("outdated"));
    fixture.remove("outdated");
    fixture.remove("running");
    fixture.write("latest-download-changed", "");
    let output = fixture.run(&update);
    status(&output, 0);
    assert_eq!(stdout(&output), format!("Unchanged: {QUALIFIED_CASK}\n"));
    assert!(!fixture.read("calls").contains("upgrade "));
    fixture.remove("latest-download-changed");
    fixture.write("outdated", "");
    fixture.write("running", "");

    let output = fixture.run(&update);
    status(&output, 3);
    assert!(stdout(&output).contains("before upgrading"));
    fixture.remove("running");
    status(&fixture.run(&update), 0);
    let calls = fixture.read("calls");
    assert!(
        calls
            .lines()
            .any(|line| line == format!("install --cask {QUALIFIED_CASK}"))
    );
    assert!(
        calls.lines().any(|line| line
            == format!("outdated --cask --quiet --greedy-auto-updates {QUALIFIED_CASK}"))
    );
    assert!(
        calls
            .lines()
            .any(|line| line == format!("upgrade --cask --greedy-auto-updates {QUALIFIED_CASK}"))
    );
    assert_eq!(
        fixture.read("changes"),
        format!("brew-cask:{QUALIFIED_CASK}\tnot installed\t1\nbrew-cask:{QUALIFIED_CASK}\t1\t2\n")
    );
}

#[test]
fn new_brew_update_formula() {
    let fixture = Fixture::new();
    let update = ["update-formula", TOKEN];
    if skipped(&fixture, &update, TOKEN) {
        return;
    }
    let invalid = fixture.run(&["update-formula", "--", "--all"]);
    status(&invalid, 2);
    assert!(fixture.read("calls").is_empty());

    fixture.formula_versions("fixture/other", "1");
    let output = fixture.run(&update);
    status(&output, 1);
    assert!(stderr(&output).contains("could not verify the installed tap"));
    assert!(!fixture.read("calls").contains("install "));
    fixture.remove("version");

    status(
        &fixture.run(&["update-formula", TOKEN, "--install-only"]),
        0,
    );
    fixture.write("probe-fails", "");
    status(&fixture.run(&update), 1);
    assert!(!fixture.read("calls").contains("upgrade "));
    fixture.remove("probe-fails");

    fixture.write("outdated", "");
    status(
        &fixture.run(&["update-formula", TOKEN, "--install-only"]),
        0,
    );
    assert!(!fixture.read("calls").contains("upgrade "));
    fixture.write("fail", "");
    status(&fixture.run(&update), 1);
    assert_eq!(
        fixture.read("changes"),
        format!("brew-formula:{TOKEN}\tnot installed\t1\n")
    );
    fixture.remove("fail");
    status(&fixture.run(&update), 0);
    let calls = fixture.read("calls");
    assert!(
        calls
            .lines()
            .any(|line| line == format!("upgrade --formula {TOKEN}"))
    );
    assert_eq!(
        fixture.read("changes"),
        format!("brew-formula:{TOKEN}\tnot installed\t1\nbrew-formula:{TOKEN}\t1\t2\n")
    );
}

#[test]
fn new_brew_update_untapped_formula() {
    let fixture = Fixture::new();
    let update = ["update-formula", "widget", "--install-only"];
    if skipped(&fixture, &update, "widget") {
        return;
    }
    let versions = "list --versions --formula widget\n";

    status(&fixture.run(&update), 0);
    assert_eq!(
        fixture.read("calls"),
        format!("{versions}install --formula widget\n{versions}")
    );
    assert_eq!(
        fixture.read("changes"),
        "brew-formula:widget\tnot installed\t1\n"
    );

    fixture.remove("calls");
    let output = fixture.run(&update);
    status(&output, 0);
    assert_eq!(stdout(&output), "Already installed: widget\n");
    assert_eq!(fixture.read("calls"), versions);

    // A version Homebrew cannot name still needs `brew list` to answer.
    fixture.write("version", "");
    fixture.remove("calls");
    let output = fixture.run(&update);
    status(&output, 0);
    assert_eq!(stdout(&output), "Already installed: widget\n");
    assert_eq!(
        fixture.read("calls"),
        format!("{versions}list --formula widget\n")
    );

    fixture.write("broken", "");
    fixture.remove("calls");
    let output = fixture.run(&update);
    status(&output, 1);
    assert!(stderr(&output).contains("Homebrew could not inspect widget"));
    assert!(!fixture.read("calls").contains("install "));
}

#[test]
fn new_brew_update_tapped_formula() {
    let fixture = Fixture::new();
    let update = ["update-formula", TOKEN, "--install-only"];
    if skipped(&fixture, &update, TOKEN) {
        return;
    }
    let by_name = "--cellar\nlist --versions --formula widget\n";
    let by_tap = format!("list --versions --formula {TOKEN}\n");

    // Without a rack there is nothing to ask about by name alone.
    status(&fixture.run(&update), 0);
    assert!(
        fixture
            .read("calls")
            .starts_with(&format!("--cellar\n{by_tap}list --formula widget\n"))
    );

    fixture.remove("calls");
    let output = fixture.run(&update);
    status(&output, 0);
    assert_eq!(stdout(&output), format!("Already installed: {TOKEN}\n"));
    assert_eq!(fixture.read("calls"), by_name);

    // One keg from another tap is enough to need the qualified query and refuse.
    fixture.formula_versions("fixture/tools", "1 2");
    fixture.receipt(Path::new("Cellar/widget/1"), "fixture/other", "1");
    fixture.remove("calls");
    let output = fixture.run(&update);
    status(&output, 1);
    assert!(stderr(&output).contains("could not verify the installed tap"));
    assert_eq!(fixture.read("calls"), format!("{by_name}{by_tap}"));
}

#[test]
fn new_brew_hold_formula() {
    let fixture = Fixture::new();
    let hold = ["hold-formula", TOKEN, "2"];
    if skipped(&fixture, &hold, TOKEN) {
        return;
    }
    let output = fixture.run(&hold);
    status(&output, 1);
    assert!(stderr(&output).contains("Refusing"));
    fixture.formula_versions("fixture/tools", "1 2");
    let output = fixture.run(&hold);
    status(&output, 1);
    assert!(stderr(&output).contains("multiple installed versions (1 2)"));
    status(&fixture.run(&["hold-formula", TOKEN, "1 2"]), 1);
    fixture.formula_versions("fixture/other", "2");
    let output = fixture.run(&hold);
    status(&output, 1);
    assert!(stderr(&output).contains("Refusing"));
    fixture.formula_versions("fixture/tools", "2");
    let output = fixture.run(&["hold-formula", TOKEN, "2", "fixture hold"]);
    status(&output, 0);
    assert_eq!(
        stdout(&output),
        format!("Held: {TOKEN} 2 (fixture hold).\n")
    );
    assert!(
        fixture
            .read("calls")
            .lines()
            .all(|line| line == "--cellar" || line.starts_with("list "))
    );
    assert!(fixture.read("changes").is_empty());
}

#[test]
fn new_brew_hold_cask() {
    let fixture = Fixture::new();
    let app = fixture.directory.join("Widget Test.app");
    let app_path = app.to_str().unwrap();
    let hold = ["hold-cask", CASK, "2", app_path, "fixture hold"];
    if skipped(&fixture, &hold, CASK) {
        return;
    }
    let output = fixture.run(&hold);
    status(&output, 1);
    assert!(stderr(&output).contains("Refusing"));
    fs::create_dir_all(app.join("Contents")).unwrap();
    fs::write(
        app.join("Contents/Info.plist"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict><key>CFBundleShortVersionString</key><string>2</string><key>CFBundleVersion</key><string>999</string></dict></plist>\n",
    )
    .unwrap();
    let output = fixture.run(&["hold-cask", CASK, "999", app_path]);
    status(&output, 1);
    assert!(stderr(&output).contains("widget is 2"));
    let output = fixture.run(&hold);
    status(&output, 0);
    assert_eq!(stdout(&output), "Held: widget 2 (fixture hold).\n");
    assert!(fixture.read("calls").is_empty());
    assert!(fixture.read("changes").is_empty());
}
