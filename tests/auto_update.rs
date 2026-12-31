#[allow(dead_code)]
#[path = "support/reports.rs"]
mod reports;
#[path = "support/scheduler.rs"]
mod scheduler;
mod support;

use std::env;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{SystemTime, UNIX_EPOCH};

use support::{FixtureCommand, World, stage_executable};
use toml_edit::DocumentMut;

const CONFIG: &str = "[vars]\ndots_profiles = \"default\"\n";

fn fixture() -> World {
    let world = World::new();
    fs::write(world.root().join("config.toml"), CONFIG).unwrap();
    fs::write(world.root().join("dots/exceptions.tsv"), "").unwrap();
    fs::write(
        world.root().join("config.local.toml"),
        "# mine\n[env]\nKEPT = \"yes\"\n",
    )
    .unwrap();
    world
}

fn prepare<'a>(world: &'a World, mut command: FixtureCommand<'a>) -> FixtureCommand<'a> {
    scheduler::schedule_with(world, &mut command);
    command
        .env("MISE_CONFIG_DIR", world.root())
        .env("MISE_CEILING_PATHS", world.base())
        .env("MISE_TRUSTED_CONFIG_PATHS", world.base())
        .env("MISE_OFFLINE", "1");
    command
}

fn dots(world: &World, args: &[&str]) -> Output {
    prepare(world, world.dots()).args(args).output().unwrap()
}

fn success(output: Output) -> (String, String) {
    assert!(output.status.success(), "{output:?}");
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn local(world: &World) -> PathBuf {
    world.root().join("config.local.toml")
}

/// The installed file that starts the job.
fn installed(world: &World) -> PathBuf {
    world.home().join(if cfg!(target_os = "macos") {
        "Library/LaunchAgents/dev.mise.dots-up.plist"
    } else {
        ".config/systemd/user/dev.mise.dots-up.service"
    })
}

fn document(path: &Path) -> DocumentMut {
    fs::read_to_string(path).unwrap().parse().unwrap()
}

fn job_table(document: &DocumentMut, name: &str) -> toml_edit::Item {
    let bootstrap = &document["bootstrap"];
    if cfg!(target_os = "macos") {
        bootstrap["macos"]["launchd"]["agents"][name].clone()
    } else {
        bootstrap["linux"]["systemd"]["units"][name].clone()
    }
}

#[test]
fn new_auto_update_sets_changes_and_turns_off() {
    let world = fixture();
    assert_eq!(
        success(dots(&world, &["auto-update"])).0,
        "auto-update: off\n"
    );
    assert!(scheduler::native_calls(&world).is_empty());

    for time in ["07:30", "21:05", "21:05"] {
        assert_eq!(
            success(dots(&world, &["auto-update", time])).0,
            format!("auto-update: on at {time}\n")
        );
        assert_eq!(scheduler::declared_time(&local(&world)).unwrap(), time);
        // Only the job itself reaches the native apply.
        let applied = world.home().join("applied.toml");
        assert_eq!(scheduler::declared_time(&applied).unwrap(), time);
        let applied = document(&applied);
        assert_eq!(applied.iter().count(), 1, "{applied}");
        assert_eq!(
            success(dots(&world, &["auto-update"])).0,
            format!("auto-update: on at {time}\n")
        );
    }
    let text = fs::read_to_string(local(&world)).unwrap();
    assert!(
        text.starts_with("# mine\n[env]\nKEPT = \"yes\"\n"),
        "{text}"
    );
    assert_eq!(text.matches("environment").count(), 1, "{text}");
    let job = job_table(&document(&local(&world)), "dots-up");
    let program = env!("CARGO_BIN_EXE_dots");
    let declared = if cfg!(target_os = "macos") {
        job["program"].as_str().unwrap().to_owned()
    } else {
        job["exec_start"].as_str().unwrap().to_owned()
    };
    assert!(
        declared.contains(Path::new(program).canonicalize().unwrap().to_str().unwrap()),
        "{declared}"
    );
    let path = job["environment"]["PATH"].as_str().unwrap();
    assert!(path.starts_with(scheduler::bin(&world).to_str().unwrap()));
    for dir in [world.home().join(".local/bin"), "/usr/local/bin".into()] {
        assert!(env::split_paths(path).any(|entry| entry == dir), "{path}");
    }
    // This root is not the default one.
    for name in ["DOTS_ROOT", "MISE_CONFIG_DIR"] {
        assert_eq!(job["environment"][name].as_str(), world.root().to_str());
    }
    assert_eq!(
        job["environment"]["DOTS_MISE_BIN"].as_str(),
        scheduler::bin(&world).join("mise").to_str()
    );

    assert_eq!(
        success(dots(&world, &["auto-update", "off"])).0,
        "auto-update: off\n"
    );
    assert_eq!(scheduler::declared_time(&local(&world)), None);
    assert_eq!(
        document(&local(&world))["vars"]["dots_auto_update"].as_str(),
        Some("off")
    );
    let removed = scheduler::native_calls(&world);
    let after = fs::read(local(&world)).unwrap();
    success(dots(&world, &["auto-update", "off"]));
    assert_eq!(scheduler::native_calls(&world), removed);
    assert_eq!(fs::read(local(&world)).unwrap(), after);
    assert_eq!(
        success(dots(&world, &["auto-update"])).0,
        "auto-update: off\n"
    );

    success(dots(&world, &["auto-update", "06:00"]));
    let text = fs::read_to_string(local(&world)).unwrap();
    assert!(!text.contains("dots_auto_update"), "{text}");
}

#[test]
fn new_auto_update_rejects_bad_times_without_writing() {
    let world = fixture();
    let before = fs::read(local(&world)).unwrap();
    for time in ["6:00", "24:00", "12:60", "noon", "OFF"] {
        let output = dots(&world, &["auto-update", time]);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "dots: give a 24-hour time as HH:MM, such as 06:00, or off\n"
        );
    }
    assert_eq!(fs::read(local(&world)).unwrap(), before);
    assert!(scheduler::native_calls(&world).is_empty());
}

#[test]
fn new_auto_update_overrides_a_shared_declaration_on_this_machine() {
    let world = fixture();
    let shared = if cfg!(target_os = "macos") {
        "[bootstrap.macos.launchd.agents.dots-up]\nprogram = \"/bin/true\"\n\
         start_calendar_interval = { hour = 4, minute = 0 }\n"
    } else {
        "[bootstrap.linux.systemd.units.dots-up]\nexec_start = \"/bin/true\"\n\
         [bootstrap.linux.systemd.units.dots-up-timer]\nunit = \"dots-up\"\n\
         on_calendar = \"*-*-* 04:00:00\"\n"
    };
    let config = format!("{CONFIG}{shared}");
    fs::write(world.root().join("config.toml"), &config).unwrap();
    let (stdout, _) = success(dots(&world, &["auto-update"]));
    assert!(
        stdout.starts_with("auto-update: declared at 04:00 but not active: it is missing"),
        "{stdout}"
    );

    let (_, stderr) = success(dots(&world, &["auto-update", "08:15"]));
    assert!(
        stderr.contains("config.toml also declares this job"),
        "{stderr}"
    );
    assert_eq!(
        success(dots(&world, &["auto-update"])).0,
        "auto-update: on at 08:15\n"
    );

    for _ in 0..2 {
        success(dots(&world, &["auto-update", "off"]));
        assert_eq!(
            success(dots(&world, &["auto-update"])).0,
            "auto-update: off\n"
        );
    }
    let job = job_table(&document(&local(&world)), "dots-up");
    if cfg!(target_os = "macos") {
        assert_eq!(job["skip"].as_bool(), Some(true));
    } else {
        assert_eq!(job["state"].as_str(), Some("absent"));
    }
    assert_eq!(
        fs::read_to_string(world.root().join("config.toml")).unwrap(),
        config
    );
}

#[test]
fn new_auto_update_reports_a_job_it_could_not_install() {
    let world = fixture();
    fs::write(world.home().join("unavailable"), "").unwrap();
    let output = dots(&world, &["auto-update", "06:00"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "dots: could not turn on daily updates: no login session; \
         retry with dots auto-update 06:00\n"
    );
    assert_eq!(
        success(dots(&world, &["auto-update"])).0,
        "auto-update: declared at 06:00 but not active: no login session; \
         run dots auto-update 06:00\n"
    );
}

#[test]
fn new_auto_update_reports_an_installed_job_that_differs() {
    let world = fixture();
    success(dots(&world, &["auto-update", "06:00"]));
    fs::write(world.home().join("differs"), "").unwrap();
    assert_eq!(
        success(dots(&world, &["auto-update"])).0,
        "auto-update: declared at 06:00 but not active: an older version is installed; \
         run dots auto-update 06:00\n"
    );
}

#[test]
fn new_auto_update_leaves_another_job_of_that_name_alone() {
    let world = fixture();
    let file = installed(&world);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "backup").unwrap();
    let before = fs::read(local(&world)).unwrap();
    let refused = |reason: &str| {
        for request in ["06:00", "off"] {
            let output = dots(&world, &["auto-update", request]);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stderr.contains(reason), "{stderr}");
        }
        assert_eq!(fs::read(&file).unwrap(), b"backup");
        assert_eq!(fs::read(local(&world)).unwrap(), before);
        assert!(scheduler::native_calls(&world).is_empty());
    };
    refused("belongs to another job");

    fs::write(
        world.root().join("config.toml"),
        format!("{CONFIG}[bootstrap.services.dots-up]\nscope = \"user\"\nrun = \"backup\"\n"),
    )
    .unwrap();
    refused("bootstrap.services.dots-up in ");
}

#[test]
fn new_auto_update_off_removes_the_declaration_before_the_job() {
    let world = fixture();
    success(dots(&world, &["auto-update", "06:00"]));

    // Without the edit, the job stays as declared.
    let state = world.root().join(".setup-state");
    let _ = fs::remove_dir_all(&state);
    fs::write(&state, "").unwrap();
    assert_eq!(dots(&world, &["auto-update", "off"]).status.code(), Some(2));
    assert!(installed(&world).exists());
    assert_eq!(
        scheduler::declared_time(&local(&world)).as_deref(),
        Some("06:00")
    );
    fs::remove_file(&state).unwrap();

    // A job that stays behind is reported, and can be removed later.
    fs::write(world.home().join("stuck"), "").unwrap();
    let output = dots(&world, &["auto-update", "off"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(scheduler::declared_time(&local(&world)), None);
    let (stdout, _) = success(dots(&world, &["auto-update"]));
    assert!(stdout.starts_with("auto-update: off, but "), "{stdout}");
    fs::remove_file(world.home().join("stuck")).unwrap();
    success(dots(&world, &["auto-update", "off"]));
    assert!(!installed(&world).exists());
}

#[test]
fn new_scheduled_job_runs_the_mise_shim() {
    let world = fixture();
    let root = world.home().join(".config/mise");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("config.toml"), CONFIG).unwrap();
    let data = world.base().join("mise/data");
    let installed = data.join("installs/dots/1.0.0/bin/dots");
    let shim = data.join("shims/dots");
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::create_dir_all(shim.parent().unwrap()).unwrap();
    stage_executable(env!("CARGO_BIN_EXE_dots"), &installed).unwrap();
    symlink(&installed, &shim).unwrap();

    success(
        prepare(&world, world.command(&installed))
            .env("DOTS_ROOT", &root)
            .env("MISE_CONFIG_DIR", &root)
            .env("MISE_INSTALLS_DIR", data.join("installs"))
            .env("MISE_OVERRIDE_CONFIG_FILENAMES", "other.toml")
            .args(["auto-update", "06:00"])
            .output()
            .unwrap(),
    );
    let job = job_table(&document(&root.join("config.local.toml")), "dots-up");
    if cfg!(target_os = "macos") {
        assert_eq!(job["program"].as_str(), shim.to_str());
        assert_eq!(job["args"].as_array().unwrap().len(), 2);
    } else {
        assert_eq!(
            job["exec_start"].as_str().unwrap(),
            format!(":\"{}\" up --plain", shim.display())
        );
    }
    assert_eq!(
        job["environment"]["MISE_INSTALLS_DIR"].as_str(),
        data.join("installs").to_str()
    );
    // The default root needs no variables naming it.
    for name in ["DOTS_ROOT", "MISE_CONFIG_DIR", "DOTS_MISE_BIN"] {
        assert!(job["environment"].get(name).is_none(), "{name}");
    }
}

#[test]
fn new_status_shows_the_schedule_and_the_last_update_that_needs_a_look() {
    let world = fixture();
    success(dots(&world, &["auto-update", "06:00"]));
    let status = |args: &[&str]| success(dots(&world, args)).0;
    let quiet = status(&["status"]);
    assert!(!quiet.contains("Updates"), "{quiet}");
    let verbose = status(&["--verbose", "status"]);
    assert!(
        verbose.contains("Updates\n  schedule — ok — on at 06:00\n"),
        "{verbose}"
    );

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    reports::save(
        &world,
        "saved-100-up.json",
        &reports::fixture("up", now - 3 * 3_600_000, 1),
    );
    let text = status(&["status"]);
    assert!(
        text.contains(
            "Updates: 1 attention\n  last dots up — attention — failed, 3 hours ago\n    \
             dots up --last\n"
        ),
        "{text}"
    );

    // A later clean run clears it.
    reports::save(&world, "saved-101-up.json", &reports::fixture("up", now, 0));
    let text = status(&["status"]);
    assert!(!text.contains("last dots up"), "{text}");
}
