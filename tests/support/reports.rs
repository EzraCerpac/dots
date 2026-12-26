use std::fs::{DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::support::{FixtureCommand, World};

pub fn dots(world: &World) -> FixtureCommand<'_> {
    let home = world.home();
    let mut command = world.dots();
    command
        .env("MISE_DATA_DIR", home.join(".local/share/mise"))
        .env("MISE_STATE_DIR", home.join(".local/state/mise"))
        .env("MISE_CACHE_DIR", home.join(".cache/mise"));
    command
}

pub fn fixture(command: &str, time: u64, status: u8) -> Value {
    json!({
        "command": command,
        "finished_at_ms": time,
        "status": status,
        "next": null,
        "stages": [],
    })
}

pub fn save(world: &World, name: &str, report: &Value) -> PathBuf {
    let dir = world.home().join(".local/state/dots/reports");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let path = dir.join(name);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    serde_json::to_writer(file, report).unwrap();
    path
}
