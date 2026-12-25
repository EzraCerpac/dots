#[path = "support/reports.rs"]
mod reports;
mod support;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use dots_cli::{report::Report, ui::transcript};
use reports::{dots, fixture, save};
use serde_json::json;
use support::World;

fn snapshot(dir: &Path) -> BTreeMap<OsString, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name(), fs::read(entry.path()).unwrap())
        })
        .collect()
}

fn guard_commands(world: &World) -> (PathBuf, PathBuf) {
    let bin = world.home().join("guard-bin");
    let calls = world.home().join("unexpected-commands");
    fs::create_dir(&bin).unwrap();
    for name in ["mise", "git", "sudo", "brew", "mas", "retry-update"] {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(bin.join(name))
            .unwrap();
        file.write_all(
            b"#!/bin/sh\nprintf '%s\\n' \"$0\" >> \"$DOTS_TEST_COMMAND_LOG\"\nexit 97\n",
        )
        .unwrap();
    }
    (bin, calls)
}

#[test]
fn new_up_last_replays_latest_saved_update_read_only() {
    let world = World::new();
    let store = world.home().join(".local/state/dots/reports");
    save(&world, "z-older.json", &fixture("up", 1000, 0));
    save(&world, "newer-sync.json", &fixture("sync", 3000, 17));
    save(&world, ".pending-update", &fixture("up", 4000, 71));

    let latest = json!({
        "command": "up",
        "finished_at_ms": 2000,
        "status": 23,
        "cancelled": true,
        "next": "retry-update",
        "stages": [{
            "id": 0,
            "label": "Package updates",
            "alongside": false,
            "outcome": "cancelled",
            "changes": [{"item": "fixture-package", "before": "1.0", "after": "1.1"}],
            "issues": [{
                "diagnostic": "Native command stopped",
                "next": "retry-update",
                "terminal_exit": 23,
            }],
        }],
    });
    save(&world, "a-latest-update.json", &latest);
    let saved = snapshot(&store);
    let report: Report = serde_json::from_value(latest).unwrap();
    let mut expected = Vec::new();
    transcript::write_report(&mut expected, &report, true).unwrap();
    assert!(expected.starts_with(b"dots up: Cancelled (exit 23)\n"));

    let config = world.root().join("config.toml");
    let original_config = fs::read(&config).unwrap();
    let (bin, calls) = guard_commands(&world);
    let piped = dots(&world)
        .env("PATH", &bin)
        .env("DOTS_TEST_COMMAND_LOG", &calls)
        .args(["up", "--last"])
        .output()
        .unwrap();
    assert_eq!(piped.status.code(), Some(23), "{piped:?}");
    assert!(piped.stderr.is_empty(), "{piped:?}");
    assert!(
        piped
            .stdout
            .ends_with("Details and logs · dots up --last\n".as_bytes()),
        "{piped:?}"
    );
    assert_eq!(piped.stdout, expected);

    let redirected_file = world.home().join("redirected-update");
    let redirected = dots(&world)
        .env("PATH", &bin)
        .env("DOTS_TEST_COMMAND_LOG", &calls)
        .args(["update", "--last"])
        .stdout(Stdio::from(File::create(&redirected_file).unwrap()))
        .output()
        .unwrap();
    assert_eq!(redirected.status.code(), Some(23), "{redirected:?}");
    assert!(redirected.stderr.is_empty(), "{redirected:?}");
    assert_eq!(fs::read(redirected_file).unwrap(), expected);
    assert_eq!(snapshot(&store), saved);
    assert_eq!(fs::read(config).unwrap(), original_config);
    assert!(!calls.exists(), "replay invoked a command: {calls:?}");
}

#[test]
fn unchanged_up_last_reports_missing_history() {
    let world = World::new();
    let output = dots(&world).args(["up", "--last"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        output
            .stderr
            .ends_with(b": no completed update report is available yet\n"),
        "{output:?}"
    );
    assert!(!world.home().join(".local/state/dots").exists());
}
