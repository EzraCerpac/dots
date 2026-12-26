use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, Seek, Write};
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use serde::Deserialize;
use toml_edit::{Document, DocumentMut, Item, Key, Table};

use crate::{config, process::Mise, run::Run};

use super::dotfiles::ApplyPlan;
use super::git::{Entry, Git, Tree, checked, invalid, local, oid, split};
use super::guard::{Dir, Image, private_dir, write_scratch};
use super::snapshot::Scratch;

#[derive(Debug)]
pub(super) struct ConfigLocation {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
}

impl std::fmt::Display for ConfigLocation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{:?}: line {}, column {}",
            self.path, self.line, self.column
        )
    }
}
impl std::error::Error for ConfigLocation {}

pub(super) struct Validated {
    _preview: tempfile::TempDir,
    revision: String,
    pub apply: ApplyPlan,
    pub source_repo: Option<config::RepoSetting>,
    pub retired: Vec<Retirement>,
    local: BTreeMap<PathBuf, Image>,
    public_before: BTreeMap<PathBuf, Image>,
    configs: BTreeMap<PathBuf, Image>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum RetirementChange {
    MachineLocal,
    Public,
}

impl Validated {
    pub(super) fn revision(&self) -> &str {
        &self.revision
    }

    pub fn pre_install_inputs_unchanged(&self, root: &Path) -> io::Result<bool> {
        Ok(self.local == local_files(root)?
            && (self.retired.is_empty() || self.public_before == public_root_configs(root)?))
    }

    pub fn changed_retirement_inputs(&self, root: &Path) -> io::Result<Option<RetirementChange>> {
        if self.local != local_files(root)? {
            return Ok(Some(RetirementChange::MachineLocal));
        }
        if self.retired.is_empty() {
            return Ok(None);
        }
        let live = Dir::open(root)?;
        for (path, expected) in &self.configs {
            if !live.read_path(path)?.git_eq(expected) {
                return Ok(Some(RetirementChange::Public));
            }
        }
        for entry in fs::read_dir(root)? {
            let path = PathBuf::from(entry?.file_name());
            if is_mise_config(&path) && !local(&path) && !self.configs.contains_key(&path) {
                return Ok(Some(RetirementChange::Public));
            }
        }
        Ok(None)
    }

    #[cfg(test)]
    pub fn retirement_inputs_unchanged(&self, root: &Path) -> io::Result<bool> {
        Ok(self.changed_retirement_inputs(root)?.is_none())
    }

    pub fn ready_to_apply(&self, git: &Git<'_>) -> io::Result<()> {
        self.check_live_inputs(git)?;
        self.check_overlay_locals()?;
        let preview = Dir::open(self._preview.path())?;
        for (path, expected) in &self.configs {
            if !preview.read_path(path)?.git_eq(expected) {
                return Err(invalid("validated configuration changed"));
            }
        }
        Ok(())
    }

    pub fn check_live_inputs(&self, git: &Git<'_>) -> io::Result<()> {
        super::verify_dev(git, &self.revision)?;
        let root = git.root();
        self.check_local_inputs(root)?;
        let live = Dir::open(root)?;
        for (path, expected) in &self.configs {
            if !live.read_path(path)?.git_eq(expected) {
                return Err(invalid("configuration inputs changed after validation"));
            }
        }
        Ok(())
    }

    pub fn check_overlay_locals(&self) -> io::Result<()> {
        self.check_local_inputs(self._preview.path())
    }

    fn check_local_inputs(&self, root: &Path) -> io::Result<()> {
        let mut local = local_files(root)?;
        for (path, original) in &self.local {
            let expected = self
                .retired
                .iter()
                .find(|row| &row.path == path)
                .map_or(original, |row| &row.after);
            if local.remove(path).as_ref() != Some(expected) {
                return Err(invalid("machine-local inputs changed after validation"));
            }
        }
        if !local.is_empty() {
            return Err(invalid("machine-local inputs changed after validation"));
        }
        Ok(())
    }
}

pub(super) struct Retirement {
    pub path: PathBuf,
    pub before: Image,
    pub after: Image,
    pub sources: BTreeSet<PathBuf>,
}

pub(super) fn validate(
    run: &Run<'_>,
    scratch: &Scratch<'_>,
    revision: &str,
    tree: &Tree,
    current: &Tree,
) -> io::Result<Validated> {
    let preview = private_dir(scratch.dir.path(), "validate-")?;
    let root = preview.path().canonicalize()?;
    let mut documents = materialize(scratch, revision, tree, &root)?;
    let local = local_files(scratch.live.root())?;
    let mut ignored = vec![
        PathBuf::from("config.local.toml"),
        PathBuf::from("miserc.toml"),
        PathBuf::from(format!("config.host-{}.toml", scratch.nonce()?)),
        PathBuf::from("locks/dots-sync"),
        PathBuf::from(".setup-state/dots-sync"),
    ];
    for (path, image) in &local {
        if is_mise_config(path) {
            let Image::Regular { bytes, .. } = image else {
                unreachable!()
            };
            documents.insert(path.clone(), parse_at(path, bytes)?);
        }
        let destination = scratch_destination(&root, path)?;
        if path == Path::new(crate::config::MANAGER_FALLBACK) {
            // This reserved path is omitted by Git sync even for an adopted
            // checkout whose shared .gitignore predates the installer.
            fs::create_dir_all(destination.parent().expect("fragment parent"))?;
        } else {
            ignored.push(path.clone());
        }
        write_scratch(&destination, image)?;
    }
    protect_future_hosts(&root)?;
    let preview_git = scratch.live.at(&root);
    let format = scratch.git.text(["rev-parse", "--show-object-format"])?;
    preview_git.get([
        "init",
        "--quiet",
        "--template=",
        &format!("--object-format={format}"),
    ])?;
    check_ignored(&preview_git, &ignored)?;
    let retired = retire(&root, &documents, &local, |source| {
        Ok(!current.contains_key(source) && source_exists(scratch.live.root(), source)?)
    })?;
    let public_before = if retired.is_empty() {
        BTreeMap::new()
    } else {
        public_root_configs(scratch.live.root())?
    };
    for row in &retired {
        let path = root.join(&row.path);
        fs::remove_file(&path)?;
        write_scratch(&path, &row.after)?;
    }
    if !matches!(fs::symlink_metadata(root.join("config.toml")), Ok(md) if md.is_file()) {
        return Err(invalid("merged configuration has no config.toml"));
    }

    let env = &run.ctx().env;
    let selected_root = config::Root::from_dir(env, &root).map_err(io::Error::other)?;
    let vars = config::Vars::read(&selected_root).map_err(io::Error::other)?;
    let selection = config::selection::read(&selected_root, env).map_err(io::Error::other)?;
    let config = probe(run, &root, MiseProbe::ConfigList, true)?;
    #[derive(Deserialize)]
    struct Entry {
        path: PathBuf,
    }
    let files: Vec<Entry> = serde_json::from_slice(&config).map_err(io::Error::other)?;
    if !files
        .iter()
        .any(|entry| entry.path == root.join("config.toml"))
        || files.iter().any(|entry| {
            !entry
                .path
                .canonicalize()
                .is_ok_and(|path| path.starts_with(&root))
        })
    {
        return Err(invalid("mise did not load the isolated configuration"));
    }
    // Native directory manifests resolve their names from the verified index.
    let objects = scratch
        .live
        .file_path([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ])?
        .canonicalize()?;
    let mut alternate = objects.as_os_str().as_encoded_bytes().to_vec();
    if alternate.contains(&b'\n') {
        return Err(invalid("unsupported Git object directory"));
    }
    alternate.push(b'\n');
    fs::write(root.join(".git/objects/info/alternates"), alternate)?;
    preview_git.get(["read-tree", revision])?;
    let apply = ApplyPlan::new(
        run,
        root.clone(),
        scratch.live.root(),
        selection.active_environments(),
    )?;
    materialize_sources(scratch, revision, tree, &root, &apply)?;
    probe(run, &root, MiseProbe::DotfilePreview, true)?;
    let private = Dir::open(&root)?;
    let mut configs = BTreeMap::new();
    if !retired.is_empty() {
        for path in documents.keys().filter(|path| !local.contains_key(*path)) {
            configs.insert(path.clone(), private.read_path(path)?);
        }
    }
    for file in files {
        let path = file.path.strip_prefix(&root).map_err(io::Error::other)?;
        if !local.contains_key(path) {
            configs.insert(path.to_owned(), private.read_path(path)?);
        }
    }
    Ok(Validated {
        _preview: preview,
        revision: revision.into(),
        apply,
        source_repo: vars.source_repo,
        retired,
        local,
        public_before,
        configs,
    })
}

fn public_root_configs(root: &Path) -> io::Result<BTreeMap<PathBuf, Image>> {
    let anchored = Dir::open(root)?;
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root)? {
        let path = PathBuf::from(entry?.file_name());
        if is_mise_config(&path) && !local(&path) {
            let image = anchored.read_path(&path)?;
            files.insert(path, image);
        }
    }
    Ok(files)
}

fn local_files(root: &Path) -> io::Result<BTreeMap<PathBuf, Image>> {
    let anchored = Dir::open(root)?;
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root)? {
        let path = PathBuf::from(entry?.file_name());
        let name = path.as_os_str().as_bytes();
        if local(&path)
            && !name.eq_ignore_ascii_case(b"locks")
            && !name.eq_ignore_ascii_case(b".setup-state")
        {
            let image = anchored.read_path(&path)?;
            if !matches!(image, Image::Regular { .. }) {
                return Err(invalid("machine-local config is not a regular file"));
            }
            files.insert(path, image);
        }
    }
    let fragment = Path::new(crate::config::MANAGER_FALLBACK);
    match fs::symlink_metadata(root.join(fragment)) {
        Ok(_) => {
            let image = anchored.read_path(fragment)?;
            if !matches!(image, Image::Regular { .. }) {
                return Err(invalid("machine-local config is not a regular file"));
            }
            files.insert(fragment.into(), image);
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) => {}
        Err(error) => return Err(error),
    }
    Ok(files)
}

fn materialize(
    scratch: &Scratch<'_>,
    revision: &str,
    tree: &Tree,
    root: &Path,
) -> io::Result<BTreeMap<PathBuf, DocumentMut>> {
    if tree.keys().any(|path| local(path)) {
        return Err(invalid("configuration tracks a machine-local file"));
    }
    // Cap even an all-empty batch.
    let files: Vec<_> = tree.iter().collect();
    for raw in files.chunks(1024) {
        materialize_raw(scratch, raw, root)?;
    }
    let configs = files
        .into_iter()
        .filter(|(path, _)| checkout_config(path))
        .map(|(path, entry)| Ok((path, entry, raw_size(root, path)?)))
        .collect::<io::Result<_>>()?;
    let mut documents = BTreeMap::new();
    filtered(scratch, revision, configs, |path, image| {
        replace_raw(root, path, image)?;
        if is_mise_config(path) {
            let Image::Regular { bytes, .. } = image else {
                return Err(invalid("configuration file is not a regular file"));
            };
            documents.insert(path.to_owned(), parse_at(path, bytes)?);
        }
        Ok(())
    })?;
    Ok(documents)
}

fn write_preview(destination: &Path, image: &Image) -> io::Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    write_scratch(destination, image)
}

fn materialize_raw(
    scratch: &Scratch<'_>,
    files: &[(&PathBuf, &Entry)],
    root: &Path,
) -> io::Result<()> {
    let single = |(path, entry): (&PathBuf, &Entry)| {
        oid(entry.oid.as_bytes())?;
        let destination = scratch_destination(root, path)?;
        write_preview(&destination, &Image::from_git(&scratch.git, Some(entry))?)
    };
    if let [file] = files {
        return single(*file);
    }
    let cat = |option: &str, files: &[(&PathBuf, &Entry)]| {
        let mut input = tempfile::tempfile_in(scratch.dir.path())?;
        for (_, entry) in files {
            writeln!(input, "{}", oid(entry.oid.as_bytes())?)?;
        }
        input.rewind()?;
        checked(
            scratch
                .git
                .output_with_stdin(["cat-file", option], input.into())?,
        )
    };

    // Supervised probes capture stdout. A singleton (including an oversized
    // file) can move that buffer directly into the image without a second copy.
    let checks = cat("--batch-check", files)?;
    let mut headers = checks.as_slice();
    let mut sizes = Vec::new();
    for (_, entry) in files {
        sizes.push(blob_header(&mut headers, &entry.oid)?);
    }
    if !headers.is_empty() {
        return Err(invalid("unexpected Git blob metadata"));
    }
    let mut start = 0;
    while start < files.len() {
        let end = start + batch_len(&sizes[start..]);
        let batch = &files[start..end];
        let lengths = &sizes[start..end];
        start = end;
        if let [file] = batch {
            single(*file)?;
            continue;
        }
        let output = cat("--batch", batch)?;
        let mut data = output.as_slice();
        for (&(path, entry), &size) in batch.iter().zip(lengths) {
            scratch.git.check_cancelled()?;
            let destination = scratch_destination(root, path)?;
            let bytes = take_blob(&mut data, &entry.oid, size)?;
            write_preview(&destination, &Image::from_blob(entry, bytes.to_vec())?)?;
        }
        if !data.is_empty() {
            return Err(invalid("unexpected Git blob data"));
        }
    }
    Ok(())
}

fn batch_len(sizes: &[usize]) -> usize {
    let mut bytes = 0usize;
    for (index, &size) in sizes.iter().enumerate() {
        if bytes.saturating_add(size) > 8 * 1024 * 1024 {
            return index.max(1);
        }
        bytes += size;
    }
    sizes.len()
}

fn blob_header(data: &mut &[u8], id: &str) -> io::Result<usize> {
    let (header, rest) = split(data, b'\n')?;
    let (actual, fields) = split(header, b' ')?;
    let (kind, size) = split(fields, b' ')?;
    if actual != id.as_bytes()
        || kind != b"blob"
        || !size.iter().all(u8::is_ascii_digit)
        || (size.len() > 1 && size[0] == b'0')
    {
        return Err(invalid("unexpected Git blob header"));
    }
    *data = rest;
    std::str::from_utf8(size)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid("invalid Git blob size"))
}

fn take_blob<'a>(data: &mut &'a [u8], id: &str, size: usize) -> io::Result<&'a [u8]> {
    if blob_header(data, id)? != size {
        return Err(invalid("Git blob size changed"));
    }
    let (bytes, rest) = data
        .split_at_checked(size)
        .ok_or_else(|| invalid("truncated Git blob"))?;
    *data = rest
        .strip_prefix(b"\n")
        .ok_or_else(|| invalid("invalid Git blob terminator"))?;
    Ok(bytes)
}

fn scratch_destination(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let path = super::git::relative(path.as_os_str().as_bytes())?;
    let mut ancestor = root.to_owned();
    for part in path.iter().take(path.components().count() - 1) {
        ancestor.push(part);
        match fs::symlink_metadata(&ancestor) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(invalid("validation path has a non-directory ancestor")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(root.join(path))
}

fn checkout_config(path: &Path) -> bool {
    is_mise_config(path)
        || (path.starts_with("conf.d") && path.extension().is_some_and(|ext| ext == "toml"))
}

fn materialize_sources(
    scratch: &Scratch<'_>,
    revision: &str,
    tree: &Tree,
    root: &Path,
    apply: &ApplyPlan,
) -> io::Result<()> {
    let sources: BTreeSet<_> = apply
        .sources()
        .filter_map(|source| source.strip_prefix(scratch.live.root()).ok())
        .collect();
    // Apply checkout filters to the selected source files and directory
    // leaves. Other incoming files are still prepared during checkout.
    let mut files = Vec::new();
    for (path, entry) in tree {
        if checkout_config(path)
            || !matches!(entry.mode.as_str(), "100644" | "100755")
            || !path.ancestors().any(|parent| sources.contains(parent))
        {
            continue;
        }
        files.push((path, entry, raw_size(root, path)?));
    }
    filtered(scratch, revision, files, |path, image| {
        replace_raw(root, path, image)
    })
}

fn input_file(scratch: &Scratch<'_>, bytes: &[u8]) -> io::Result<Stdio> {
    let mut input = tempfile::tempfile_in(scratch.dir.path())?;
    input.write_all(bytes)?;
    input.rewind()?;
    Ok(input.into())
}

fn raw_size(root: &Path, path: &Path) -> io::Result<u64> {
    fs::symlink_metadata(scratch_destination(root, path)?).map(|raw| raw.len())
}

fn replace_raw(root: &Path, path: &Path, image: &Image) -> io::Result<()> {
    let destination = scratch_destination(root, path)?;
    fs::remove_file(&destination)?;
    write_scratch(&destination, image)
}

/// Git 2.43 cuts batch output at 2 GiB. No built-in conversion grows a blob
/// 256 times, even with `ident`, CRLF and a wide encoding together.
const BATCH_BLOB_LIMIT: u64 = 8 * 1024 * 1024;

/// Read files, given with their raw sizes, as `Image::checkout` does. Those
/// that only need Git's own conversions share a single process.
fn filtered(
    scratch: &Scratch<'_>,
    revision: &str,
    files: Vec<(&PathBuf, &Entry, u64)>,
    mut accept: impl FnMut(&Path, &Image) -> io::Result<()>,
) -> io::Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let mut input = Vec::new();
    for (path, _, _) in &files {
        input.extend_from_slice(path.as_os_str().as_bytes());
        input.push(0);
    }
    let attrs = format!("--attr-source={revision}");
    // With `--all`, Git leaves out a missing filter. Asked for by name, it
    // reads the same as a driver called "unspecified".
    let attributes = checked(scratch.git.output_with_stdin(
        [&attrs, "check-attr", "--all", "-z", "--stdin"],
        input_file(scratch, &input)?,
    )?)?;
    let mut attributes = attributes.as_slice();
    let mut driven = BTreeSet::new();
    while !attributes.is_empty() {
        let (path, rest) = split(attributes, 0)?;
        let (name, rest) = split(rest, 0)?;
        let (_, rest) = split(rest, 0)?;
        attributes = rest;
        if name == b"filter" {
            driven.insert(path);
        }
    }
    let mut batch = Vec::new();
    for (path, entry, size) in files {
        // One filter process serves a whole batch and can stop filtering the
        // rest of it. Links are never converted, and batch input drops the
        // blanks between an object ID and its path.
        if !driven.contains(path.as_os_str().as_bytes())
            && size <= BATCH_BLOB_LIMIT
            && matches!(entry.mode.as_str(), "100644" | "100755")
            && !matches!(path.as_os_str().as_bytes().first(), Some(b' ' | b'\t'))
        {
            batch.push((path, entry));
        } else {
            accept(
                path,
                &Image::checkout(&scratch.git, revision, path, Some(entry))?,
            )?;
        }
    }
    let Some((_, first)) = batch.first() else {
        return Ok(());
    };
    let mut input = Vec::new();
    for (path, entry) in &batch {
        write!(input, "{} ", oid(entry.oid.as_bytes())?)?;
        input.extend_from_slice(path.as_os_str().as_bytes());
        input.push(0);
    }
    // Git reports the size before conversion, so it cannot delimit the contents.
    // A header with this sync's random name can.
    let nonce = scratch.nonce()?;
    let header = |entry: &Entry| format!("{} blob {nonce}\n", entry.oid).into_bytes();
    // Keep only one file in memory.
    let mut output = tempfile::tempfile_in(scratch.dir.path())?;
    checked(scratch.git.output_into(
        [
            &attrs,
            "cat-file",
            &format!("--batch=%(objectname) %(objecttype) {nonce}"),
            "--filters",
            "-z",
        ],
        input_file(scratch, &input)?,
        &mut output,
    )?)?;
    output.rewind()?;
    let mut output = io::BufReader::new(output);
    let mut line = Vec::new();
    output.read_until(b'\n', &mut line)?;
    if line != header(first) {
        return Err(invalid("unexpected Git blob header"));
    }
    for (index, (path, entry)) in batch.iter().enumerate() {
        scratch.git.check_cancelled()?;
        let next = batch.get(index + 1).map(|(_, entry)| header(entry));
        let mut bytes = Vec::new();
        loop {
            let start = bytes.len();
            let count = output.read_until(b'\n', &mut bytes)?;
            match &next {
                Some(next) if bytes[start..] == **next => {
                    bytes.truncate(start);
                    break;
                }
                None if count == 0 => break,
                _ if count == 0 => return Err(invalid("truncated Git blob")),
                _ => {}
            }
        }
        if bytes.pop() != Some(b'\n') {
            return Err(invalid("invalid Git blob terminator"));
        }
        accept(path, &Image::from_blob(entry, bytes)?)?;
    }
    Ok(())
}

pub(super) fn overlay_environments(run: &Run<'_>, root: &Path) -> io::Result<String> {
    let env = &run.ctx().env;
    let private = config::Root::from_dir(env, root).map_err(io::Error::other)?;
    let selection = config::selection::read(&private, env).map_err(io::Error::other)?;
    Ok(selection.active_environments())
}

pub(super) fn command(
    run: &Run<'_>,
    root: &Path,
    args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
    preview: bool,
) -> io::Result<Command> {
    let preview = preview
        .then(|| overlay_environments(run, root))
        .transpose()?;
    command_selected(run, root, args, preview.as_deref())
}

pub(super) fn isolated_apply(run: &Run<'_>, root: &Path) -> io::Result<Command> {
    let mut cmd = command_selected(
        run,
        root,
        ["bootstrap", "dotfiles", "apply", "--yes"],
        Some(""),
    )?;
    cmd.env("HOME", root).env("MISE_HISTORY_ENABLED", "0");
    Ok(cmd)
}

/// Preview commands take their selectors from the validation checkout. Live
/// commands use the current selection, read when each one is built.
fn command_selected(
    run: &Run<'_>,
    root: &Path,
    args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
    preview: Option<&str>,
) -> io::Result<Command> {
    let mise = Mise::new(run.ctx()).map_err(io::Error::other)?;
    let mut argv = vec![OsString::from("-C"), root.as_os_str().to_owned()];
    argv.extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
    let mut cmd = mise.command_active(argv).map_err(io::Error::other)?;
    cmd.current_dir(root)
        .env("MISE_CONFIG_DIR", root)
        .env("MISE_AUTO_INSTALL", "0")
        .env("MISE_EXEC_AUTO_INSTALL", "0")
        .stdin(Stdio::null());
    if let Some(environments) = preview {
        // The validation checkout has no user-provided global config discovery.
        // Retain the real HOME and selection so native rendering resolves paths
        // and machine overrides the same way it does after installation.
        cmd.env("MISE_ENV", environments)
            .env("MISE_TRUSTED_CONFIG_PATHS", root)
            .env("MISE_NO_HOOKS", "1")
            .env_remove("MISE_GLOBAL_CONFIG_FILE")
            .env_remove("MISE_CONFIG_FILE")
            .env(
                "MISE_SYSTEM_CONFIG_DIR",
                root.join(".dots-no-system-config"),
            )
            .env(
                "MISE_SYSTEM_CONFIG_FILE",
                root.join(".dots-no-system-config/config.toml"),
            )
            .env("MISE_CEILING_PATHS", root)
            .env("MISE_OFFLINE", "1")
            .env("MISE_AUTO_UPDATE", "0")
            .env("MISE_CACHE_DIR", root.join(".dots-cache"))
            .env("MISE_STATE_DIR", root.join(".dots-state"))
            .env("MISE_TMP_DIR", root.join(".dots-tmp"))
            .env_remove("MISE_LOG_FILE")
            .env("DOTS_ROOT", root);
    }
    Ok(cmd)
}

#[derive(Clone, Copy)]
pub(super) enum MiseProbe {
    ConfigList,
    DotfileStatus,
    DotfilePreview,
}

impl MiseProbe {
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::ConfigList => &["config", "ls", "--json"],
            Self::DotfileStatus => &["bootstrap", "dotfiles", "status", "--json"],
            Self::DotfilePreview => &[
                "bootstrap",
                "dotfiles",
                "apply",
                "--dry-run",
                "--force",
                "--yes",
            ],
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::ConfigList => "mise config ls",
            Self::DotfileStatus => "mise bootstrap dotfiles status",
            Self::DotfilePreview => "mise bootstrap dotfiles apply --dry-run",
        }
    }
}

#[derive(Debug)]
pub(super) struct ProbeFailure {
    operation: &'static str,
    status: ExitStatus,
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.operation, self.status)
    }
}

impl std::error::Error for ProbeFailure {}

pub(super) fn probe(
    run: &Run<'_>,
    root: &Path,
    operation: MiseProbe,
    preview: bool,
) -> io::Result<Vec<u8>> {
    if run.cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let output = run.probe(command(run, root, operation.args(), preview)?)?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(io::Error::other(ProbeFailure {
            operation: operation.name(),
            status: output.status,
        }))
    }
}

fn check_ignored(git: &Git<'_>, paths: &[PathBuf]) -> io::Result<()> {
    let mut input = tempfile::tempfile_in(git.root().join(".git"))?;
    for path in paths {
        input.write_all(path.as_os_str().as_bytes())?;
        input.write_all(&[0])?;
    }
    input.rewind()?;
    let expected = paths.iter().collect::<std::collections::BTreeSet<_>>();
    let output = git
        .command([
            "-c",
            "core.excludesFile=/dev/null",
            "check-ignore",
            "--no-index",
            "-z",
            "--stdin",
        ])?
        .stdin(Stdio::from(input))
        .output()?;
    let output = checked(output)?;
    let actual = super::git::records(&output)
        .map(super::git::relative)
        .collect::<io::Result<std::collections::BTreeSet<_>>>()?;
    if !expected.iter().all(|path| actual.contains(path.as_path())) {
        return Err(invalid("merged ignore rules expose machine-local files"));
    }
    Ok(())
}

/// Check the root patterns as well as the native selector probes. One
/// ignored sample cannot prove that a specific future host stays ignored.
fn protect_future_hosts(root: &Path) -> io::Result<()> {
    const PREFIX: &[u8] = b"config.host-";
    const SUFFIX: &[u8] = b".toml";
    let Image::Regular { bytes, .. } = Dir::open(root)?.read_path(Path::new(".gitignore"))? else {
        return Err(invalid(
            "no root ignore rules protect future host selectors",
        ));
    };
    let mut protected = false;
    let patterns = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    for line in patterns.split(|&byte| byte == b'\n') {
        let mut line = line.strip_suffix(b"\r").unwrap_or(line);
        while let Some(trimmed) = line.strip_suffix(b" ") {
            line = trimmed;
        }
        if line.is_empty() || line.starts_with(b"#") || line.ends_with(b"/") {
            continue;
        }
        let negated = line.starts_with(b"!");
        if negated {
            line = &line[1..];
        }
        line = line.strip_prefix(b"/").unwrap_or(line);
        while let Some(name) = line.strip_prefix(b"**/") {
            line = name;
        }
        if requires_parent_component(line) {
            continue;
        }

        let wildcard = |byte: &u8| matches!(byte, b'*' | b'?' | b'[' | b'\\');
        let prefix = line.iter().position(wildcard).unwrap_or(line.len());
        let suffix = line.iter().rposition(wildcard).map_or(0, |last| last + 1);
        if negated {
            let first = line[..prefix].to_ascii_lowercase();
            let last = line[suffix..].to_ascii_lowercase();
            if (first.starts_with(PREFIX) || PREFIX.starts_with(&first))
                && (last.ends_with(SUFFIX) || SUFFIX.ends_with(&last))
            {
                protected = false;
            }
        } else if suffix == prefix + 1
            && line[prefix] == b'*'
            && PREFIX.starts_with(&line[..prefix])
            && SUFFIX.ends_with(&line[suffix..])
        {
            protected = true;
        }
    }
    if protected {
        Ok(())
    } else {
        Err(invalid("merged ignore rules expose future host selectors"))
    }
}

fn requires_parent_component(pattern: &[u8]) -> bool {
    let mut first_member = None;
    for (index, &byte) in pattern.iter().enumerate() {
        match (first_member, byte) {
            (None, b'[') => {
                let negated = matches!(pattern.get(index + 1), Some(b'!' | b'^'));
                first_member = Some(index + 1 + usize::from(negated));
            }
            (Some(_), b'[' | b'\\') => return false,
            (Some(first), b']') if index > first => first_member = None,
            (None, b'/') => return true,
            _ => {}
        }
    }
    false
}

pub(super) fn is_mise_config(path: &Path) -> bool {
    path.components().count() == 1
        && path.to_str().is_some_and(|name| {
            name == "miserc.toml"
                || name == "config.toml"
                || (name.starts_with("config.") && name.ends_with(".toml"))
        })
}

fn parse_at(path: &Path, bytes: &[u8]) -> io::Result<DocumentMut> {
    let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
    text.parse::<DocumentMut>().map_err(|error| {
        let start = error.span().map_or(0, |span| span.start);
        let prefix = bytes.get(..start).unwrap_or_default();
        let line = prefix.iter().filter(|b| **b == b'\n').count() + 1;
        let column = prefix.iter().rev().take_while(|b| **b != b'\n').count() + 1;
        io::Error::other(ConfigLocation {
            path: path.into(),
            line,
            column,
        })
    })
}

fn retire(
    root: &Path,
    docs: &BTreeMap<PathBuf, DocumentMut>,
    machine: &BTreeMap<PathBuf, Image>,
    survives_live: impl Fn(&Path) -> io::Result<bool>,
) -> io::Result<Vec<Retirement>> {
    let text = match Dir::open(root)?.read_path(Path::new("dots/retired-declarations"))? {
        Image::Absent => return Ok(Vec::new()),
        Image::Regular { bytes, .. } => String::from_utf8(bytes).map_err(io::Error::other)?,
        _ => return Err(invalid("retired declarations must be a regular file")),
    };
    let mut by_file = BTreeMap::<PathBuf, BTreeSet<String>>::new();
    for row in text.lines() {
        let Some((key, source)) = retired_row(row) else {
            continue;
        };
        let source_path = Path::new(source);
        if source_exists(root, source_path)? || survives_live(source_path)? {
            continue;
        }
        let locations = docs
            .iter()
            .filter_map(|(path, doc)| {
                let item = doc.get("dotfiles")?.as_table_like()?.get(&key)?;
                Some((path.clone(), item))
            })
            .collect::<Vec<_>>();
        let [(path, Item::Table(table))] = locations.as_slice() else {
            continue;
        };
        if !machine.contains_key(path)
            || table.is_implicit()
            || table.is_dotted()
            || table.iter().any(|(_, item)| !item.is_value())
            || table.get("source").and_then(Item::as_str) != Some(source)
        {
            continue;
        }
        by_file.entry(path.clone()).or_default().insert(key);
    }
    by_file
        .into_iter()
        .map(|(path, names)| {
            let Image::Regular { bytes, mode } = &machine[&path] else {
                unreachable!()
            };
            let original = std::str::from_utf8(bytes).map_err(io::Error::other)?;
            let parsed = Document::parse(original).map_err(io::Error::other)?;
            let Some(entries) = parsed.get("dotfiles").and_then(Item::as_table_like) else {
                return Err(invalid("missing retired dotfile declarations"));
            };
            let mut ranges = Vec::new();
            let mut sources = BTreeSet::new();
            for name in names {
                let table = entries
                    .get(&name)
                    .and_then(Item::as_table)
                    .ok_or_else(|| invalid("retired declaration changed while editing"))?;
                ranges.push(declaration_range(original, table)?);
                if let Some(source) = table.get("source").and_then(Item::as_str) {
                    sources.insert(PathBuf::from(source));
                }
            }
            let mut after = original.to_owned();

            ranges.sort_by_key(|span| (span.start, span.end));
            let mut combined: Vec<Range<usize>> = Vec::new();
            for range in ranges {
                if let Some(last) = combined.last_mut().filter(|last| last.end >= range.start) {
                    last.end = last.end.max(range.end);
                } else {
                    combined.push(range);
                }
            }
            for range in combined.into_iter().rev() {
                after.replace_range(range, "");
            }
            after.parse::<DocumentMut>().map_err(io::Error::other)?;
            Ok(Retirement {
                path: path.to_owned(),
                before: Image::Regular {
                    bytes: bytes.clone(),
                    mode: *mode,
                },
                after: Image::Regular {
                    bytes: after.into_bytes(),
                    mode: *mode,
                },
                sources,
            })
        })
        .collect()
}

pub(super) fn source_exists(root: &Path, path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(root.join(path)) {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

fn retired_row(row: &str) -> Option<(String, &str)> {
    if row.contains('\0') {
        return None;
    }
    let (path, source) = row.split_once('\t')?;
    let keys = Key::parse(path).ok()?;
    let [section, key] = keys.as_slice() else {
        return None;
    };
    if section.get() != "dotfiles"
        || key.get().is_empty()
        || source.contains(['\\', '\t'])
        || source
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return None;
    }
    Some((key.get().to_owned(), source))
}

fn declaration_range(original: &str, table: &Table) -> io::Result<Range<usize>> {
    let heading = table
        .span()
        .ok_or_else(|| invalid("retired header has no source range"))?;
    let last = table
        .iter()
        .filter_map(|(_, item)| item.span())
        .map(|span| span.end)
        .max()
        .unwrap_or(heading.end);
    let header = whole_line(original, heading);
    let mut start = header.start;
    let mut end = whole_line(original, last..last).end;
    if start == 0 {
        // Drop the separator when the first table is removed.
        end += original[end..]
            .strip_prefix("\r\n")
            .map_or_else(|| usize::from(original[end..].starts_with('\n')), |_| 2);
    } else {
        let after_previous = start - 1;
        let previous = original[..after_previous]
            .rfind('\n')
            .map_or(0, |pos| pos + 1);
        if original[previous..after_previous]
            .trim_end_matches('\r')
            .is_empty()
        {
            start = previous;
        }
    }
    Ok(start..end)
}

fn whole_line(original: &str, span: Range<usize>) -> Range<usize> {
    let start = original[..span.start].rfind('\n').map_or(0, |pos| pos + 1);
    let end = original[span.end..]
        .find('\n')
        .map_or(original.len(), |pos| span.end + pos + 1);
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::tests::{fixture_commit, git_fixture};

    #[test]
    fn raw_batch_stops_at_the_byte_budget_and_isolates_oversized_blobs() {
        let limit = 8 * 1024 * 1024;
        assert_eq!(batch_len(&[1, limit - 1, 0, 1]), 3);
        assert_eq!(batch_len(&[0, limit + 1]), 1);
        assert_eq!(batch_len(&[limit + 1, 0]), 1);
        assert_eq!(batch_len(&[1, usize::MAX]), 1);
    }

    #[test]
    fn raw_batch_rejects_bad_headers_sizes_and_framing() {
        let id = "a".repeat(40);
        for reply in [
            " missing\n",
            " tree 1\nx\n",
            " blob +1\nx\n",
            " blob 01\nx\n",
            " blob 18446744073709551616\n",
            " blob 1 extra\nx\n",
            " blob 1",
            " blob 1\n",
            " blob 1\nx",
            " blob 1\nx\0",
            " blob 2\nxy\n",
        ] {
            let data = format!("{id}{reply}");
            assert!(
                take_blob(&mut data.as_bytes(), &id, 1).is_err(),
                "{reply:?}"
            );
        }
        let data = format!("{id} blob 1\nx\n");
        for wrong in [&id[..39], &"b".repeat(40)] {
            assert!(take_blob(&mut data.as_bytes(), wrong, 1).is_err());
        }
    }

    #[test]
    fn raw_batch_preserves_binary_files_modes_links_and_config_filters() -> io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (_world, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        let root = git.root();
        fs::create_dir(root.join("conf.d"))?;
        fs::write(root.join(".gitattributes"), "*.toml text eol=crlf\n")?;
        for path in ["conf.d/settings.toml", "ordinary.toml"] {
            fs::write(root.join(path), "# text\n")?;
        }
        let bytes = b"\xff\0\nblob 7\n\n";
        fs::write(root.join("binary\nfile"), bytes)?;
        fs::write(root.join("empty"), [])?;
        fs::write(root.join("executable"), bytes)?;
        fs::set_permissions(root.join("executable"), fs::Permissions::from_mode(0o755))?;
        symlink("binary\nfile", root.join("link"))?;
        git.get(["add", "."])?;
        let rev = fixture_commit(&git, "mixed preview");
        let scratch = Scratch::new(&git, &root.join(".git"))?;
        let tree = git.tree(&rev)?;
        let preview = private_dir(scratch.dir.path(), "preview-")?;
        let dest = preview.path();
        materialize(&scratch, &rev, &tree, dest)?;
        for (path, mode) in [("binary\nfile", 0o644), ("executable", 0o755)] {
            assert_eq!(fs::read(dest.join(path))?, bytes);
            assert_eq!(
                fs::metadata(dest.join(path))?.permissions().mode() & 0o777,
                mode
            );
        }
        assert!(fs::read(dest.join("empty"))?.is_empty());
        assert_eq!(fs::read_link(dest.join("link"))?, Path::new("binary\nfile"));
        assert_eq!(fs::read(dest.join("conf.d/settings.toml"))?, b"# text\r\n");
        assert_eq!(fs::read(dest.join("ordinary.toml"))?, b"# text\n");
        Ok(())
    }

    /// A tree built from the index, because APFS refuses some of these names.
    fn filter_fixture(git: &Git<'_>, attributes: &str, files: &[(&[u8], &str, &[u8])]) -> String {
        let blob = |bytes: &[u8]| {
            let mut input = tempfile::tempfile().unwrap();
            input.write_all(bytes).unwrap();
            input.rewind().unwrap();
            let output = git.output_with_stdin(["hash-object", "-w", "--stdin"], input.into());
            oid(checked(output.unwrap()).unwrap().trim_ascii()).unwrap()
        };
        let mut rows = Vec::new();
        let attributes: (&[u8], _, _) = (b".gitattributes", "100644", attributes.as_bytes());
        for (path, mode, bytes) in std::iter::once(&attributes).chain(files) {
            write!(rows, "{mode} {}\t", blob(bytes)).unwrap();
            rows.extend_from_slice(path);
            rows.push(0);
        }
        git.update_index(&rows).unwrap();
        fixture_commit(git, "filtered files")
    }

    /// Compare the shared reader with one checkout per file.
    fn assert_filtered(git: &Git<'_>, rev: &str) -> io::Result<BTreeMap<PathBuf, Image>> {
        let scratch = Scratch::new(git, &git.root().join(".git"))?;
        let tree = git.tree(rev)?;
        let files = tree.iter().map(|(path, entry)| (path, entry, 1)).collect();
        let mut read = BTreeMap::new();
        filtered(&scratch, rev, files, |path, image| {
            assert!(read.insert(path.to_owned(), image.clone()).is_none());
            Ok(())
        })?;
        assert_eq!(read.len(), tree.len());
        for (path, entry) in &tree {
            let single = Image::checkout(git, rev, path, Some(entry))?;
            assert!(read[path] == single, "{path:?}");
        }
        Ok(read)
    }

    #[test]
    fn filtered_batch_survives_a_process_filter_that_aborts() -> io::Result<()> {
        let (world, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        let filter = world.path().join("filter.sh");
        fs::write(
            &filter,
            r#"get() {
    size=$(dd bs=1 count=4 2>/dev/null)
    [ -n "$size" ] || exit 0
    size=$((0x$size))
    [ "$size" -gt 4 ] || return 1
    data=$(dd bs=1 count=$((size - 4)) 2>/dev/null)
}
list() { all=; while get; do all="$all$data
"; done; }
line() { printf '%04x%s\n' $((${#1} + 5)) "$1"; }
flush() { printf 0000; }
list; line git-filter-server; line version=2; flush
list; line capability=smudge; flush
while :; do
    list; head=$all
    list; body=${all%?}
    case $head in *pathname=a*) line status=abort; flush; continue ;; esac
    line status=success; flush
    printf '%04x%s' $((${#body} + 4)) "$(printf %s "$body" | tr a-z A-Z)"; flush; flush
done
"#,
        )?;
        let process = format!("sh '{}'", filter.display());
        git.get(["config", "filter.fx.process", &process])?;
        git.get(["config", "filter.unspecified.process", &process])?;
        let rev = filter_fixture(
            &git,
            "*.fx filter=fx\n*.named filter=unspecified\n",
            &[
                (b"a.fx", "100644", b"aborted"),
                (b"a.named", "100644", b"aborted"),
                (b"b.fx", "100644", b"filtered"),
                (b"b.named", "100644", b"filtered"),
                (b"c", "100644", b"plain"),
            ],
        );
        let read = assert_filtered(&git, &rev)?;
        for (path, expected) in [
            ("a.fx", "aborted"),
            ("a.named", "aborted"),
            ("b.fx", "FILTERED"),
            ("b.named", "FILTERED"),
            ("c", "plain"),
        ] {
            assert!(
                matches!(&read[Path::new(path)], Image::Regular { bytes, .. } if bytes == expected.as_bytes()),
                "{path}"
            );
        }
        Ok(())
    }

    #[test]
    fn filtered_batch_reads_what_single_checkouts_read() -> io::Result<()> {
        let (_world, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        for (key, value) in [
            ("filter.grow.smudge", "cat; printf '\\ngrown\\n\\n'"),
            ("filter.broken.smudge", "exit 3"),
        ] {
            git.get(["config", key, value])?;
        }
        let big = vec![b'\n'; 300_000];
        let rev = filter_fixture(
            &git,
            "*.crlf text eol=crlf\n*.id ident\n*.wide text working-tree-encoding=UTF-16LE\n*.grow filter=grow\n*.broken filter=broken\n",
            &[
                (b"a.crlf", "100644", b"one\ntwo\n"),
                (b"b.id", "100755", b"$Id$\n"),
                (b"c.wide", "100644", b"wide\n"),
                (b"d.grow", "100755", b"grown"),
                (b"e.broken", "100644", b"kept\n"),
                (b"empty", "100644", b""),
                (b"empty.crlf", "100644", b""),
                (b"same 1", "100644", b"\xff\0 no newline"),
                (b"same 2", "100644", b"\xff\0 no newline"),
                (b"big", "100644", &big),
                (b" leading.crlf", "100644", b"space\n"),
                (b"\tleading.crlf", "100644", b"tab\n"),
                (b"dir/ in  side \t.crlf", "100644", b"inner\n"),
                (b"trailing ", "100644", b"trailing"),
                (b"new\nline.crlf", "100644", b"newline\n"),
                (b"return\r", "100644", b"return"),
                (b"\"quoted\".crlf", "100644", b"quoted\n"),
                (b"-dash.crlf", "100644", b"dash\n"),
                (b"link.crlf", "120000", b"a.crlf\n"),
                (b"non\xffutf8.crlf", "100644", b"bytes\n"),
            ],
        );
        let read = assert_filtered(&git, &rev)?;
        let crlf = Path::new("new\nline.crlf");
        assert!(
            matches!(&read[crlf], Image::Regular { bytes, .. } if bytes == b"newline\r\n"),
            "filters did not run"
        );
        Ok(())
    }

    #[test]
    fn filtered_batch_fails_with_its_filter_object_or_process() -> io::Result<()> {
        let (_world, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        git.get(["config", "filter.fx.required", "true"])?;
        let rev = filter_fixture(
            &git,
            "b filter=fx\n",
            &[
                (b"a", "100644", b"a"),
                (b"b", "100644", b"b"),
                (b"c", "100644", b"c"),
            ],
        );
        let scratch = Scratch::new(&git, &git.root().join(".git"))?;
        let read = |tree: &Tree| {
            let files = tree.iter().map(|(path, entry)| (path, entry, 1)).collect();
            let mut read = 0;
            filtered(&scratch, &rev, files, |_, _| {
                read += 1;
                Ok(())
            })
            .map(|()| read)
        };
        let tree = git.tree(&rev)?;
        for (smudge, works) in [("cat", true), ("exit 3", false), ("kill -9 $PPID", false)] {
            git.get(["config", "filter.fx.smudge", smudge])?;
            assert_eq!(read(&tree).is_ok_and(|count| count == 5), works, "{smudge}");
        }
        git.get(["config", "filter.fx.smudge", "cat"])?;
        // Raw materialization already refused non-blobs for the filtered `b`.
        for (id, paths) in [
            ("a".repeat(40), ["a", "b", "c"].as_slice()),
            (rev.clone(), &["a", "c"]),
        ] {
            for &path in paths {
                let mut tree = tree.clone();
                tree.get_mut(Path::new(path)).unwrap().oid = id.clone();
                assert!(read(&tree).is_err(), "{path} {id}");
            }
        }
        Ok(())
    }

    #[test]
    fn raw_batch_rejects_missing_objects_and_non_blobs() -> io::Result<()> {
        let (_world, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        let rev = fixture_commit(&git, "non-blob");
        let scratch = Scratch::new(&git, &git.root().join(".git"))?;
        for oid in ["a".repeat(40), rev.clone(), rev[..8].to_owned()] {
            let entry = Entry {
                mode: "100644".into(),
                oid,
            };
            let mut tree = Tree::from([("missing".into(), entry.clone())]);
            assert!(materialize(&scratch, &rev, &tree, scratch.dir.path()).is_err());
            tree.insert("second".into(), entry);
            assert!(materialize(&scratch, &rev, &tree, scratch.dir.path()).is_err());
            assert!(!scratch.dir.path().join("missing").exists());
        }
        Ok(())
    }

    #[test]
    fn protects_future_host_selectors_even_with_a_specific_negation() {
        let fixture = tempfile::tempdir().unwrap();
        let ignore = fixture.path().join(".gitignore");
        for pattern in [
            "/config.host-*.toml\n",
            "/config.host-*.toml\n!config.host-readme.md\n",
            "!/**/config.host-tomorrow.toml\n**/config.host-*.toml\n",
            "*.toml\n!/config.toml\n",
        ] {
            fs::write(&ignore, pattern).unwrap();
            assert!(protect_future_hosts(fixture.path()).is_ok(), "{pattern}");
        }
        for pattern in [
            "/config.host-today.toml\n",
            "/config.host-*.toml\n!/config.host-tomorrow.toml\n",
            "/config.host-*.toml\n!/**/config.host-tomorrow.toml\n",
            "/config.host-*.toml\n!/config.host-[a/b].toml\n",
        ] {
            fs::write(&ignore, pattern).unwrap();
            assert!(protect_future_hosts(fixture.path()).is_err(), "{pattern}");
        }
    }

    #[test]
    fn cutover_scratch_destination_declines_symlink_ancestors_before_materialization() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        fs::create_dir(root.join("inside")).unwrap();
        std::os::unix::fs::symlink("inside", root.join("alias")).unwrap();

        assert!(scratch_destination(root, Path::new("inside/file")).is_ok());
        assert!(scratch_destination(root, Path::new("alias/file")).is_err());
        assert!(!root.join("inside/file").exists());
    }

    #[test]
    fn retirement_compares_decoded_source_and_preserves_other_tables() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        fs::create_dir(root.join("dots")).unwrap();
        fs::write(root.join("dots/retired-declarations"),
            b"dotfiles.gone\tdotfiles/gone\ndotfiles.backslash\tdotfiles\\backslash\ndotfiles.duplicate\tdotfiles/duplicate\n").unwrap();
        let config = r#"# keep this comment
[dotfiles.gone]
source = """dotfiles/gone"""

[dotfiles.backslash]
source = 'dotfiles\backslash'

[dotfiles.gone-too]
source = "dotfiles/gone"

[dotfiles.duplicate]
source = "dotfiles/duplicate"
"#;
        let path = PathBuf::from("config.local.toml");
        let documents = BTreeMap::from([
            (path.clone(), config.parse().unwrap()),
            (
                PathBuf::from("config.toml"),
                "[dotfiles.duplicate]\nsource='dotfiles/duplicate'\n"
                    .parse()
                    .unwrap(),
            ),
        ]);
        let files = BTreeMap::from([(
            path,
            Image::Regular {
                bytes: config.as_bytes().to_vec(),
                mode: 0o600,
            },
        )]);
        let result = retire(root, &documents, &files, |_| Ok(false)).unwrap();
        assert_eq!(result.len(), 1);
        let Image::Regular { bytes, mode } = &result[0].after else {
            panic!("retirement must produce a regular config")
        };
        let text = std::str::from_utf8(bytes).unwrap();
        assert_eq!(*mode, 0o600);
        assert!(text.starts_with("# keep this comment\n"));
        assert!(!text.contains("[dotfiles.gone]"));
        assert!(text.contains("[dotfiles.gone-too]"));
        assert!(text.contains("[dotfiles.backslash]"));
        assert!(text.contains("[dotfiles.duplicate]"));
    }

    #[test]
    fn retirement_rows_decode_quoted_keys_and_reject_wrong_namespaces_and_paths() {
        assert_eq!(
            retired_row(" 'dotfiles' . 'name.with space'\ttemplates/file"),
            Some(("name.with space".into(), "templates/file"))
        );
        for row in [
            "vars.setting\ttemplates/file",
            "dotfiles.name.extra\ttemplates/file",
            "dotfiles.name.\ttemplates/file",
            "dotfiles.name",
            "dotfiles.name\ttemplates/file\textra",
        ] {
            assert!(retired_row(row).is_none(), "{row:?}");
        }
        for source in [
            "/absolute",
            "../outside",
            ".",
            "a/.",
            "a/",
            "a//b",
            "a/../b",
            "a\\b",
        ] {
            assert!(
                retired_row(&format!("dotfiles.name\t{source}")).is_none(),
                "{source:?}"
            );
        }
        assert!(retired_row("dotfiles.name\t.hidden/my..file").is_some());
    }

    fn retirement_fixture(config: &str, rows: &str) -> io::Result<Vec<Retirement>> {
        retirement_fixture_with_source(config, rows, |_| Ok(false))
    }

    fn retirement_fixture_with_source(
        config: &str,
        rows: &str,
        surviving: impl Fn(&Path) -> io::Result<bool>,
    ) -> io::Result<Vec<Retirement>> {
        let fixture = tempfile::tempdir()?;
        fs::create_dir(fixture.path().join("dots"))?;
        fs::write(fixture.path().join("dots/retired-declarations"), rows)?;
        let file = PathBuf::from("config.local.toml");
        let parsed = config.parse::<DocumentMut>().map_err(io::Error::other)?;
        let docs = BTreeMap::from([(file.clone(), parsed)]);
        let machine = BTreeMap::from([(
            file,
            Image::Regular {
                bytes: config.as_bytes().to_vec(),
                mode: 0o600,
            },
        )]);
        retire(fixture.path(), &docs, &machine, surviving)
    }

    #[test]
    fn retirement_keeps_a_source_that_still_exists_in_the_live_checkout() {
        let live = tempfile::tempdir().unwrap();
        fs::create_dir(live.path().join("templates")).unwrap();
        fs::write(live.path().join("templates/file"), b"ignored live input").unwrap();
        let config = "[dotfiles.name]\nmode = 'template'\nsource = 'templates/file'\n";
        let rows = "dotfiles.name\ttemplates/file\n";
        assert!(
            retirement_fixture_with_source(config, rows, |path| source_exists(live.path(), path))
                .unwrap()
                .is_empty()
        );
        assert_eq!(retirement_fixture(config, rows).unwrap().len(), 1);
    }

    #[test]
    fn retirement_keeps_missing_template_sources_with_different_decoded_spellings() {
        for source in [
            "templates/other",
            "templates/./file",
            "./templates/file",
            "templates//file",
            "templates/file/",
            "templates\\file",
            "~/templates/file",
        ] {
            let local = format!("[dotfiles.name]\nmode = 'template'\nsource = '{source}'\n");
            assert!(
                retirement_fixture(&local, "dotfiles.name\ttemplates/file\n")
                    .unwrap()
                    .is_empty(),
                "{source:?}"
            );
        }
    }

    #[test]
    fn retirement_rejects_malformed_input_and_keeps_dotted_or_nested_definitions() {
        for malformed in [
            "[dotfiles.name]\nsource='templates/file'\n[dotfiles.name]\n",
            "[dotfiles.name\nsource='templates/file'\n",
            "[dotfiles.name]\nsource='templates/file\n",
            "[dotfiles.name]\nsource=['templates/file'\n",
        ] {
            assert!(retirement_fixture(malformed, "dotfiles.name\ttemplates/file\n").is_err());
        }
        for dotted_or_nested in [
            "dotfiles.name.source='templates/file'\n",
            "[dotfiles]\nname.source='templates/file'\n",
            "[dotfiles.name]\nsource='templates/file'\n[dotfiles.name.nested]\nx=1\n",
            "[[dotfiles.name]]\nsource='templates/file'\n",
        ] {
            assert!(
                retirement_fixture(dotted_or_nested, "dotfiles.name\ttemplates/file\n")
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn retirement_removes_only_the_table_and_its_separator_including_crlf() {
        let top = "# leading comment\n[env]\nKEPT = 'yes'\n";
        let bottom = "\n# following comment\n[settings]\nexperimental = false";
        let table = "[dotfiles.\"one.two\"]\nsource = '''templates/file'''\n";
        let row = "dotfiles . 'one.two'\ttemplates/file\n";
        for (local, expected) in [
            (format!("{top}\n{table}"), top.into()),
            (format!("{table}\n{top}"), top.into()),
            (
                format!("{top}\n{table}{bottom}").replace('\n', "\r\n"),
                format!("{top}{bottom}").replace('\n', "\r\n"),
            ),
        ] {
            let edits = retirement_fixture(&local, row).unwrap();
            assert_eq!(edits.len(), 1);
            assert_eq!(
                &edits[0].after,
                &Image::Regular {
                    bytes: expected.into_bytes(),
                    mode: 0o600
                }
            );
        }
    }

    #[test]
    fn invalid_herdr_rows_preserve_the_header_while_the_valid_neighbor_retires() {
        let kept = "[dotfiles.herdr]\nsource = 'templates/herdr.tera'\n";
        let local = format!("{kept}\n[dotfiles.neighbor]\nsource = 'templates/neighbor.tera'\n");
        for invalid in [
            "dotfiles.herdr",
            "env.X\ttemplates/herdr.tera",
            "dotfiles.herdr.child\ttemplates/herdr.tera",
            "dotfiles.\ttemplates/herdr.tera",
            "dotfiles.herdr\ttemplates/herdr.tera\textra",
            "dotfiles.herdr\ttemplates/.",
            "dotfiles.herdr\ttemplates/",
            "dotfiles.herdr\t.",
            "dotfiles.herdr\t../outside",
            "dotfiles.herdr\t/outside",
            "dotfiles.herdr\ttemplates\\herdr.tera",
        ] {
            assert!(retired_row(invalid).is_none(), "{invalid:?}");
            let rows = format!("{invalid}\ndotfiles.neighbor\ttemplates/neighbor.tera\n");
            let edits = retirement_fixture(&local, &rows).unwrap();
            assert_eq!(edits.len(), 1);
            assert_eq!(
                edits[0].after,
                Image::Regular {
                    bytes: kept.as_bytes().to_vec(),
                    mode: 0o600
                }
            );
        }
    }

    #[test]
    fn exact_herdr_row_keeps_nested_and_array_headers_with_the_same_missing_source() {
        let row = "dotfiles.herdr\ttemplates/herdr.tera\n";
        for header in ["[dotfiles.herdr.more]", "[[dotfiles.herdr]]"] {
            let local = format!("{header}\nsource = 'templates/herdr.tera'\n");
            assert!(
                retirement_fixture(&local, row).unwrap().is_empty(),
                "{header}"
            );
        }
        let exact = "[dotfiles.herdr]\nsource = 'templates/herdr.tera'\n";
        assert_eq!(retirement_fixture(exact, row).unwrap().len(), 1);
    }

    #[test]
    fn cr59_an_invalid_retirement_row_does_not_skip_its_valid_neighbor() {
        let local = "[dotfiles.good]\nsource = 'templates/good'\n";
        let rows = "dotfiles.bad\ttemplates/bad\0name\ndotfiles.good\ttemplates/good\n";
        assert!(retired_row(rows.lines().next().unwrap()).is_none());
        assert_eq!(retirement_fixture(local, rows).unwrap().len(), 1);
    }

    #[test]
    fn cr60_nested_only_negations_preserve_root_host_protection() {
        let fixture = tempfile::tempdir().unwrap();
        let ignore = fixture.path().join(".gitignore");
        for pattern in [
            "!*/config.host-tomorrow.toml",
            "!/subdir/**/config.host-tomorrow.toml",
        ] {
            fs::write(&ignore, format!("/config.host-*.toml\n{pattern}\n")).unwrap();
            assert!(protect_future_hosts(fixture.path()).is_ok(), "{pattern}");
        }
    }
}
