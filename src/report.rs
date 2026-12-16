use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Write};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nix::{libc, unistd::geteuid};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tempfile::Builder;

use crate::Env;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Command {
    Status,
    Plan,
    Up,
    Sync,
    Apply,
    Test,
    Add,
    Remove,
    Bootstrap,
    Remote,
    Bundle,
    Backup,
    Restore,
}

impl Command {
    pub const ALL: [Self; 13] = [
        Self::Status,
        Self::Plan,
        Self::Up,
        Self::Sync,
        Self::Apply,
        Self::Test,
        Self::Add,
        Self::Remove,
        Self::Bootstrap,
        Self::Remote,
        Self::Bundle,
        Self::Backup,
        Self::Restore,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Plan => "plan",
            Self::Up => "up",
            Self::Sync => "sync",
            Self::Apply => "apply",
            Self::Test => "test",
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Bootstrap => "bootstrap",
            Self::Remote => "remote",
            Self::Bundle => "bundle",
            Self::Backup => "backup",
            Self::Restore => "restore",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StageId(pub(crate) usize);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub item: String,
    pub before: String,
    pub after: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Issue {
    pub diagnostic: String,
    pub next: String,
    pub tail: Option<String>,
    #[serde(default, with = "log_path")]
    pub log: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_exit: Option<u8>,
}

impl Issue {
    pub fn new(diagnostic: impl Into<String>, next: impl Into<String>) -> Self {
        Self {
            diagnostic: diagnostic.into(),
            next: next.into(),
            tail: None,
            log: None,
            terminal_exit: None,
        }
    }
}

mod log_path {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        path: &Option<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match path.as_deref().map(Path::as_os_str) {
            Some(path) => match path.to_str() {
                Some(text) => serializer.serialize_some(text),
                None => serializer.serialize_some(path.as_bytes()),
            },
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PathBuf>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum StoredPath {
            Text(String),
            Bytes(Vec<u8>),
        }

        Ok(
            Option::<StoredPath>::deserialize(deserializer)?.map(|path| match path {
                StoredPath::Text(text) => text.into(),
                StoredPath::Bytes(bytes) => OsString::from_vec(bytes).into(),
            }),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Completed,
    Deferred,
    Skipped,
    Failed,
    Cancelled,
}

impl Outcome {
    pub fn from_hook_status(status: u8) -> Self {
        match status {
            0 => Self::Completed,
            3 => Self::Deferred,
            4 => Self::Skipped,
            _ => Self::Failed,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Stage {
    pub id: StageId,
    pub label: String,
    pub alongside: bool,
    pub outcome: Option<Outcome>,
    pub changes: Vec<Change>,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub command: Command,
    pub finished_at_ms: u64,
    pub status: u8,
    #[serde(default)]
    pub cancelled: bool,
    pub next: Option<String>,
    pub stages: Vec<Stage>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Id(String);

#[derive(Debug)]
pub struct Entry {
    pub id: Id,
    pub command: Command,
    pub finished_at_ms: u64,
    pub status: u8,
}

pub(crate) fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn dir(env: &Env) -> io::Result<PathBuf> {
    let state = env.state_dir()?;
    ensure_directory(&state, 0o022)?;
    let dir = state.join("reports");
    ensure_directory(&dir, 0o077)?;
    Ok(dir)
}

pub(crate) fn ensure_directory(path: &Path, forbidden_mode: u32) -> io::Result<()> {
    check_directory(path, forbidden_mode).or_else(|error| {
        if error.kind() != io::ErrorKind::NotFound {
            return Err(error);
        }
        DirBuilder::new().mode(0o700).recursive(true).create(path)?;
        check_directory(path, forbidden_mode)
    })
}

pub(crate) fn check_directory(path: &Path, forbidden_mode: u32) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.mode() & forbidden_mode != 0
        || metadata.uid() != geteuid().as_raw()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is not an owner-controlled state directory",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file: File = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.mode() & 0o077 != 0 || metadata.uid() != geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} must be a private file owned by this user",
                path.display()
            ),
        ));
    }
    Ok(serde_json::from_reader(BufReader::new(file))?)
}

pub(crate) fn write_json(file: &mut File, data: &(impl Serialize + ?Sized)) -> io::Result<()> {
    let mut buffer = BufWriter::new(file);
    serde_json::to_writer(&mut buffer, data)?;
    buffer.flush()
}

const SAVED_PREFIX: &str = "saved-";

fn publication_order(name: &str) -> Option<u64> {
    let (order, _) = name
        .strip_suffix(".json")?
        .strip_prefix(SAVED_PREFIX)?
        .split_once('-')?;
    order.parse().ok()
}

pub(crate) fn save(env: &Env, report: &Report, log_id: Option<&str>) -> io::Result<()> {
    #[derive(Serialize)]
    struct Stored<'a> {
        #[serde(flatten)]
        report: &'a Report,
        #[serde(skip_serializing_if = "Option::is_none")]
        log_id: Option<&'a str>,
    }

    let dir = dir(env)?;
    let mut pending = Builder::new().prefix(".pending-").tempfile_in(&dir)?;
    write_json(pending.as_file_mut(), &Stored { report, log_id })?;
    let token = pending
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("ASCII generated name");
    // Lock allocation through publication. A save that stops before publication
    // leaves no final filename to count.
    let guard = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&dir)?;
    guard.lock()?;
    // Retention keeps recent reports, including the highest published order.
    let mut last = 0;
    for entry in fs::read_dir(&dir)? {
        if let Some(order) = entry?.file_name().to_str().and_then(publication_order) {
            last = last.max(order);
        }
    }
    let order = last
        .checked_add(1)
        .ok_or_else(|| io::Error::other("saved report publication order exhausted"))?;
    let final_path = dir.join(format!("{SAVED_PREFIX}{order}-{token}.json"));
    pending.persist_noclobber(final_path)?;
    Ok(())
}

fn candidates(env: &Env) -> io::Result<Vec<Id>> {
    let state = env.state_dir()?;
    let dir = state.join("reports");
    for (path, forbidden_mode) in [(&state, 0o022), (&dir, 0o077)] {
        match check_directory(path, forbidden_mode) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        }
    }
    let mut files = Vec::new();
    for file in fs::read_dir(dir)? {
        if let Ok(name) = file?.file_name().into_string()
            && name.ends_with(".json")
        {
            files.push(Id(name));
        }
    }
    Ok(files)
}

impl Entry {
    fn order(&self) -> (Option<u64>, u64, &str) {
        (
            publication_order(&self.id.0),
            self.finished_at_ms,
            &self.id.0,
        )
    }
}

fn read_entry(env: &Env, id: Id, command: Option<Command>) -> Option<(Entry, Report)> {
    let report: Report = read_json(&path(env, &id).ok()?).ok()?;
    if command.is_some_and(|wanted| wanted != report.command) {
        return None;
    }
    let entry = Entry {
        id,
        command: report.command,
        finished_at_ms: report.finished_at_ms,
        status: report.status,
    };
    Some((entry, report))
}

pub fn list(env: &Env, command: Option<Command>) -> io::Result<Vec<Entry>> {
    list_with(env, command, |_| ())
        .map(|entries| entries.into_iter().map(|(entry, ())| entry).collect())
}

/// Project only what the listing needs while the validated report is in hand.
/// In particular, do not keep every report's log tails in memory.
pub(crate) fn list_with<T>(
    env: &Env,
    command: Option<Command>,
    summarize: impl Fn(&Report) -> T,
) -> io::Result<Vec<(Entry, T)>> {
    let mut reports = Vec::new();
    for id in candidates(env)? {
        if let Some((entry, report)) = read_entry(env, id, command) {
            let summary = summarize(&report);
            reports.push((entry, summary));
        }
    }
    reports.sort_unstable_by(|(a, _), (b, _)| b.order().cmp(&a.order()));
    Ok(reports)
}

pub(crate) fn latest(env: &Env, command: Command) -> io::Result<Option<Report>> {
    let mut files = candidates(env)?;
    files.sort_unstable_by_key(|id| std::cmp::Reverse(publication_order(&id.0)));
    let mut best: Option<(Entry, Report)> = None;
    for id in files {
        // Older filenames lack publication numbers. Compare timestamps and
        // names within a tie, just as a full listing does.
        if let Some((entry, _)) = &best
            && publication_order(&id.0) < entry.order().0
        {
            break;
        }
        if let Some((entry, report)) = read_entry(env, id, Some(command))
            && best
                .as_ref()
                .is_none_or(|(current, _)| entry.order() > current.order())
        {
            best = Some((entry, report));
        }
    }
    Ok(best.map(|(_, report)| report))
}

pub fn load(env: &Env, id: &Id) -> io::Result<Report> {
    let state = env.state_dir()?;
    check_directory(&state, 0o022)?;
    let dir = state.join("reports");
    check_directory(&dir, 0o077)?;
    read_json(&dir.join(&id.0))
}

/// The saved file identified by an entry returned from `list`.
pub(crate) fn path(env: &Env, id: &Id) -> io::Result<PathBuf> {
    Ok(env.state_dir()?.join("reports").join(&id.0))
}

/// Keep recent reports per command. Only published reports reference log runs,
/// so runs still writing their logs never participate in retention.
pub(crate) fn prune(env: &Env, command: Command) -> io::Result<()> {
    #[derive(Deserialize)]
    struct StoredLogs {
        log_id: Option<String>,
    }

    const KEEP: usize = 10;
    let directory = dir(env)?;
    for entry in list(env, Some(command))?.into_iter().skip(KEEP) {
        let path = directory.join(&entry.id.0);
        let old: StoredLogs = match read_json(&path) {
            Ok(old) => old,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Some(log_id) = old.log_id {
            crate::supervisor::remove_run_logs(env, &log_id)?;
        }
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn fragment_dir(path: &Path) -> io::Result<&Path> {
    let dir = path
        .parent()
        .filter(|dir| dir.is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "stage fragment must have an absolute path",
            )
        })?;
    check_directory(dir, 0o077)?;
    Ok(dir)
}

pub(crate) fn save_fragment(path: &Path, stages: &[Stage]) -> io::Result<()> {
    let dir = fragment_dir(path)?;
    let mut pending = Builder::new().prefix(".fragment-").tempfile_in(dir)?;
    write_json(pending.as_file_mut(), stages)?;
    pending.persist(path)?;
    Ok(())
}

pub(crate) fn load_fragment(path: &Path) -> io::Result<Vec<Stage>> {
    fragment_dir(path)?;
    read_json(path)
}
