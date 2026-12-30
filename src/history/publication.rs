//! The checkpoints a push adds to the destination host branch are the unit of
//! inspection. Current enrollment cannot account for a path removed from it.

use std::cell::{LazyCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::process::{Command, Output};
use std::str;

use serde::Deserialize;

use crate::{Fail, config::RepoSetting};

const LOCAL: &str = "refs/heads/main";
const MARKER: &str = ".mise-history/format.toml";
const MANIFEST: &str = ".mise-history/manifest.json";
const MARKER_LIMIT: usize = 64 * 1024;
const MANIFEST_LIMIT: usize = 4 * 1024 * 1024;
const PAYLOAD_LIMIT: usize = 256 * 1024 * 1024;
/// How much content to hold at once. The audit reads a larger blob by itself.
const READ_AHEAD_LIMIT: usize = 16 * 1024 * 1024;
/// How many checkpoints to list at once.
const READ_AHEAD_CHECKPOINTS: usize = 32;
const MAGIC: &[u8] = b"mise-encrypted-file-v1\n";
const REVIEW: &str = "Keep the current store and inspect the checkpoint in a private copy. To publish fresh history, copy your configuration with encrypted tracking, set its history origin and dots_state_repo to an empty private repository, and run dots backup with a separate MISE_STATE_DIR";
const RECONCILE: &str = "Inspect and reconcile the destination host branch in a separate private clone, then retry backup";

pub(super) fn allows_plaintext(output: Output) -> Result<bool, Fail> {
    match (output.status.success(), line(&output.stdout)) {
        (true, b"true") => Ok(true),
        (true, b"false") => Ok(false),
        _ => Err(refusal(
            "could not read mise's effective history.allow_plaintext_history setting",
            "Check the setting with `dots mise settings get history.allow_plaintext_history` and retry backup",
        )),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GitAccess<'a> {
    Local,
    Remote,
    Ssh,
    Http(&'a str),
    CheckHttp(&'a str),
}

impl GitAccess<'_> {
    pub(super) fn is_local(self) -> bool {
        matches!(self, Self::Local | Self::CheckHttp(_))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HttpPolicy {
    Exact(String),
    Default,
}

pub(super) fn git_environment(
    access: GitAccess<'_>,
) -> impl Iterator<Item = (&'static str, &'static str)> {
    const LOCAL: &[(&str, &str)] = &[("GIT_ALLOW_PROTOCOL", "")];
    const NONINTERACTIVE: &[(&str, &str)] = &[
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_ASKPASS", ""),
        ("SSH_ASKPASS", ""),
        ("SSH_ASKPASS_REQUIRE", "never"),
        ("GCM_INTERACTIVE", "never"),
    ];
    let settings = if access.is_local() {
        LOCAL
    } else {
        NONINTERACTIVE
    };
    [
        ("LC_ALL", "C"),
        ("GIT_NO_REPLACE_OBJECTS", "1"),
        ("GIT_GRAFT_FILE", "/dev/null"),
        ("GIT_NO_LAZY_FETCH", "1"),
        ("GIT_OPTIONAL_LOCKS", "0"),
    ]
    .into_iter()
    .chain(settings.iter().copied())
    .chain((access == GitAccess::Ssh).then_some(("GIT_SSH_COMMAND", "ssh -oBatchMode=yes")))
}

pub(super) fn has_ssh_launcher<'a>(env: impl Fn(&str) -> Option<&'a OsStr>) -> bool {
    env("GIT_SSH_COMMAND").is_some()
        || env("GIT_SSH").is_some()
        || env("GIT_SSH_VARIANT").is_some_and(|value| value != "ssh" && value != "auto")
}

pub(super) fn git_parameters<'a>(
    access: GitAccess<'_>,
    mut env: impl Iterator<Item = (&'a OsStr, Option<&'a OsStr>)>,
) -> Option<OsString> {
    if access == GitAccess::Local {
        return None;
    }
    let mut parameters = env
        .find_map(|(key, value)| (key == "GIT_CONFIG_PARAMETERS").then_some(value).flatten())
        .unwrap_or_default()
        .to_owned();
    if !access.is_local() {
        append_disabled_parameter(&mut parameters, "credential.interactive");
    }
    if let GitAccess::Http(url) | GitAccess::CheckHttp(url) = access {
        parameters = without_redirects(Some(&parameters), url);
    }
    Some(parameters)
}

fn without_redirects(prior: Option<&OsStr>, match_url: &str) -> OsString {
    let mut parameters = prior.unwrap_or_default().to_owned();
    // Git ignores one final slash on a config prefix. Include it to match
    // the full transport URL, even when that URL already ends in a slash.
    append_disabled_parameter(
        &mut parameters,
        &format!("http.{match_url}/.followRedirects"),
    );
    parameters
}

fn append_disabled_parameter(parameters: &mut OsString, key: &str) {
    if !parameters.is_empty() {
        parameters.push(" ");
    }
    let key = key.replace('\'', "'\\''");
    parameters.push(format!("'{key}'='false'"));
}

pub(super) fn constrain_http(command: &mut Command, policy: Option<&HttpPolicy>) {
    if let Some(policy) = policy {
        let prior = command
            .get_envs()
            .find_map(|(key, value)| (key == "GIT_CONFIG_PARAMETERS").then_some(value).flatten());
        let parameters = match policy {
            HttpPolicy::Exact(url) => without_redirects(prior, url),
            HttpPolicy::Default => {
                let mut parameters = prior.unwrap_or_default().to_owned();
                append_disabled_parameter(&mut parameters, "http.followRedirects");
                parameters
            }
        };
        command.env("GIT_CONFIG_PARAMETERS", parameters);
    }
}

pub(super) fn is_http(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

pub(super) fn http_policy(
    run_git: &impl Fn(&[&str], GitAccess<'_>) -> Result<Output, Fail>,
    url: &str,
) -> Result<Option<HttpPolicy>, Fail> {
    if !is_http(url) {
        return Ok(None);
    }
    // Git's remote-curl adds a trailing slash before matching configuration.
    let match_url = if url.ends_with('/') {
        url.to_owned()
    } else {
        format!("{url}/")
    };
    let proof = run_git(
        &[
            "config",
            "--get-urlmatch",
            "http.followRedirects",
            &match_url,
        ],
        GitAccess::CheckHttp(&match_url),
    )?;
    // A URL-specific setting is evidence only if Git resolves it here.
    Ok(Some(
        if proof.status.success() && line(&proof.stdout) == b"false" && proof.stderr.is_empty() {
            HttpPolicy::Exact(match_url)
        } else {
            HttpPolicy::Default
        },
    ))
}

/// Read-only preflight for native sync. The launcher is bound to the native
/// bare store and applies git_environment. The origin and branch have already
/// passed backup's checks, and local is the resulting saved checkpoint.
/// `feed` runs the same local git with a whole input.
pub(super) fn preflight(
    run_git: impl Fn(&[&str], GitAccess<'_>) -> Result<Output, Fail>,
    feed: impl Fn(&[&str], &str) -> io::Result<Output>,
    branch: &str,
    origin: &str,
    local: &str,
    ssh_launcher: bool,
) -> Result<Option<HttpPolicy>, Fail> {
    let blocked = || refusal("could not verify saved settings history", RECONCILE);
    let read = |args: &[&str]| {
        let output = run_git(args, GitAccess::Local)?;
        output
            .status
            .success()
            .then_some(output.stdout)
            .ok_or_else(blocked)
    };
    if read(&["rev-parse", "--is-shallow-repository"])? != b"false\n" {
        return Err(blocked());
    }
    let local_tip = || -> Result<Option<String>, Fail> {
        let output = read(&["for-each-ref", "--format=%(objectname) %(refname)", LOCAL])?;
        let Some(id) = line(&output).strip_suffix(b" refs/heads/main") else {
            return if output.is_empty() {
                Ok(None)
            } else {
                Err(blocked())
            };
        };
        parse_oid(id)
            .map(str::to_owned)
            .map(Some)
            .ok_or_else(blocked)
    };
    let expected = RepoSetting::parse(origin).map_err(|_| blocked())?;
    let split_routes = || {
        refusal(
            "cannot verify history publication through different fetch and push routes",
            "Configure one verified route for fetching and pushing this private history, then retry backup",
        )
    };
    let routes = || -> Result<(Vec<u8>, String), Fail> {
        let commands = run_git(
            &[
                "config",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^remote\..*\.(uploadpack|receivepack|vcs)$",
            ],
            GitAccess::Local,
        )?;
        match commands.status.code() {
            Some(1) if commands.stdout.is_empty() && commands.stderr.is_empty() => {}
            Some(0) => {
                let prefix = format!("remote.{origin}.");
                if commands
                    .stdout
                    .split(|&b| b == 0)
                    .any(|key| key.starts_with(prefix.as_bytes()))
                {
                    return Err(split_routes());
                }
            }
            _ => return Err(blocked()),
        }
        let routes = read(&["remote", "show", "-n", "--", origin])?;
        let text = str::from_utf8(&routes).map_err(|_| blocked())?;
        let mut fetch = text
            .lines()
            .filter_map(|line| line.strip_prefix("  Fetch URL: "));
        let mut push = text
            .lines()
            .filter_map(|line| line.strip_prefix("  Push  URL: "))
            .peekable();
        let url = fetch
            .next()
            .filter(|url| !url.is_empty())
            .ok_or_else(blocked)?;
        if fetch.next().is_some() || !expected.matches(url) {
            return Err(blocked());
        }
        if push.peek().is_none() || push.any(|route| route != url) {
            return Err(split_routes());
        }
        let url = url.to_owned();
        Ok((routes, url))
    };
    let route = routes()?;
    let url = route.1.as_str();
    let http = http_policy(&run_git, url)?;
    let access = if url.starts_with("http://") {
        // Audit locally so the optional query cannot send Git's configured
        // authentication over cleartext before the audit decides to publish.
        None
    } else if let Some(policy) = &http {
        match policy {
            HttpPolicy::Exact(match_url) => Some(GitAccess::Http(match_url)),
            HttpPolicy::Default => None,
        }
    } else if url.starts_with("ssh://") || !url.contains("://") {
        if ssh_launcher {
            None
        } else {
            let ssh = run_git(
                &[
                    "config",
                    "--null",
                    "--get-regexp",
                    r"^(core\.sshcommand|ssh\.variant)$",
                ],
                GitAccess::Local,
            )?;
            let standard = match ssh.status.code() {
                Some(1) => ssh.stdout.is_empty() && ssh.stderr.is_empty(),
                Some(0) => ssh.stdout.strip_suffix(b"\0").is_some_and(|records| {
                    records
                        .split(|&b| b == 0)
                        .all(|record| matches!(record, b"ssh.variant\nssh" | b"ssh.variant\nauto"))
                }),
                _ => false,
            };
            // An explicit launcher may route service commands differently.
            // Leave it to native sync after auditing the full local range.
            standard.then_some(GitAccess::Ssh)
        }
    } else {
        Some(GitAccess::Remote)
    };
    let dest = format!("refs/heads/{branch}");
    let remote_tip = || -> Result<Option<String>, Fail> {
        let Some(access) = access else {
            return Ok(None);
        };
        let output = run_git(
            &["ls-remote", "--refs", "--exit-code", "--", origin, &dest],
            access,
        )?;
        match output.status.code() {
            Some(2) if output.stdout.is_empty() && output.stderr.is_empty() => Ok(None),
            Some(0) => {
                let (id, name) = split_byte(line(&output.stdout), b'\t').ok_or_else(blocked)?;
                if name != dest.as_bytes() {
                    return Err(blocked());
                }
                parse_oid(id)
                    .map(str::to_owned)
                    .map(Some)
                    .ok_or_else(blocked)
            }
            _ => Err(blocked()),
        }
    };
    if parse_oid(local.as_bytes()).is_none() {
        return Err(blocked());
    }
    let remote = remote_tip()?;
    if Some(local) != remote.as_deref() {
        // If the remote commit is unfamiliar, avoid fetching into the store.
        // Auditing all local ancestors is a safe superset in that case.
        let known_remote = if let Some(remote) = remote.as_deref() {
            let object = run_git(&["cat-file", "-t", remote], GitAccess::Local)?;
            if object.status.success() {
                if object.stdout != b"commit\n" {
                    return Err(blocked());
                }
                Some(remote)
            } else {
                None
            }
        } else {
            None
        };
        // Native v1 reconciles to a push only if the resulting tree matches
        // the local saved tree. A merge adds the remote parent and that same
        // tree. Neither makes any unchecked local ancestor reachable.
        audit(&read, &feed, local, known_remote)?;
    }
    if routes()? != route || remote_tip()? != remote || local_tip()?.as_deref() != Some(local) {
        return Err(refusal(
            "the local or destination checkpoint changed during verification",
            "Retry backup",
        ));
    }
    Ok(http)
}

fn refusal(diagnostic: impl std::fmt::Display, next: &str) -> Fail {
    Fail::new(1, format!("{diagnostic}. {next}."))
}

fn split_byte(output: &[u8], byte: u8) -> Option<(&[u8], &[u8])> {
    let at = output.iter().position(|&b| b == byte)?;
    Some((&output[..at], &output[at + 1..]))
}

fn line(output: &[u8]) -> &[u8] {
    output.strip_suffix(b"\n").unwrap_or(output)
}

fn parse_oid(id: &[u8]) -> Option<&str> {
    (matches!(id.len(), 40 | 64)
        && id
            .iter()
            .all(|&b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && id.iter().any(|&b| b != b'0'))
    .then(|| str::from_utf8(id).ok())
    .flatten()
}

fn audit(
    read: &impl Fn(&[&str]) -> Result<Vec<u8>, Fail>,
    feed: &impl Fn(&[&str], &str) -> io::Result<Output>,
    local: &str,
    remote: Option<&str>,
) -> Result<(), Fail> {
    let mut args = vec!["rev-list", "--reverse", "--topo-order", local];
    let exclude = remote.map(|id| format!("^{id}"));
    args.extend(exclude.as_deref());
    args.push("--");
    let commits = read(&args)?;
    if commits.is_empty() {
        return Ok(());
    }
    let commits: Vec<&[u8]> = line(&commits).split(|&b| b == b'\n').collect();
    let ahead = RefCell::new(None);
    let read = &|args: &[&str]| {
        let ahead = ahead.borrow();
        let answer = ahead
            .as_ref()
            .and_then(|ahead: &ReadAhead<_>| ahead.answer(args));
        answer.map_or_else(|| read(args), Ok)
    };
    let mut manifests = HashMap::new();
    let mut saved_manifests = HashMap::new();
    let mut markers = HashSet::new();
    let mut checked = HashSet::new();
    for (index, id) in commits.iter().enumerate() {
        if index % READ_AHEAD_CHECKPOINTS == 0 {
            let end = commits.len().min(index + READ_AHEAD_CHECKPOINTS);
            // Let go of one group before reading the next.
            ahead.take();
            ahead.replace(Some(ReadAhead::new(feed, &commits[index..end])));
        }
        let id = parse_oid(id)
            .ok_or_else(|| refusal("could not enumerate the checkpoints to publish", REVIEW))?;
        let unverified = |path: &str| {
            refusal(
                format!("cannot verify history path {path:?} in checkpoint {id}"),
                REVIEW,
            )
        };
        let tree = read(&["ls-tree", "-rz", "--full-tree", id, "--"])
            .map_err(|_| unverified("<checkpoint tree>"))?;
        let tree = tree
            .strip_suffix(b"\0")
            .ok_or_else(|| unverified("<checkpoint tree>"))?;
        let entries: Vec<Entry<'_>> = tree
            .split(|&b| b == 0)
            .map(|record| {
                Entry::parse(record).ok_or_else(|| {
                    let path =
                        split_byte(record, b'\t').and_then(|(_, path)| str::from_utf8(path).ok());
                    unverified(path.unwrap_or("<invalid tree entry>"))
                })
            })
            .collect::<Result<_, _>>()?;
        let unique: HashSet<_> = entries.iter().map(|entry| entry.path).collect();
        if unique.len() != entries.len() {
            return Err(unverified("<duplicate tree entry>"));
        }
        let metadata = |path| {
            entries
                .iter()
                .find(|entry| entry.path == path && entry.mode == "100644")
                .ok_or_else(|| unverified(path))
        };
        let marker = metadata(MARKER)?;
        if markers.insert(marker.oid.to_owned()) {
            let body = blob(read, marker.oid, MARKER_LIMIT).ok_or_else(|| unverified(MARKER))?;
            let format = str::from_utf8(&body)
                .ok()
                .and_then(|input| input.parse::<toml_edit::DocumentMut>().ok())
                .and_then(|doc| doc.get("format")?.as_integer());
            if format != Some(1) {
                return Err(unverified(MARKER));
            }
        }
        let manifest = metadata(MANIFEST)?;
        cache_manifest(read, &mut manifests, manifest.oid).ok_or_else(|| unverified(MANIFEST))?;
        saved_manifests.insert(id.to_owned(), manifest.oid.to_owned());
        let ancestry = LazyCell::new(|| read(&["rev-list", id, "--"]).ok());
        for entry in entries {
            let path = entry.path;
            let (root, _) = path.split_once('/').unwrap_or((path, ""));
            let (root, variant) = root
                .split_once('@')
                .map_or((root, None), |(root, variant)| (root, Some(variant)));
            match (root, variant) {
                _ if matches!(path, MARKER | MANIFEST) => continue,
                ("config", None) => {
                    let ancestors = ancestry.as_deref().ok_or_else(|| unverified(path))?;
                    if !config_payload(read, ancestors, path, &mut manifests, &mut saved_manifests)
                        .ok_or_else(|| unverified(path))?
                    {
                        continue;
                    }
                }
                ("home" | "config", Some(variant))
                    if !variant.is_empty() && !variant.contains('@') => {}
                ("home", None) => {}
                _ => return Err(unverified(path)),
            }
            if !checked.insert((path.to_owned(), entry.mode.to_owned(), entry.oid.to_owned())) {
                continue;
            }
            let data = blob(read, entry.oid, PAYLOAD_LIMIT).ok_or_else(|| unverified(path))?;
            if entry.mode != "100644" || !encrypted_file(&data, path) {
                return Err(refusal(
                    format!(
                        "plaintext or invalid encrypted payload at {path:?} in checkpoint {id}"
                    ),
                    REVIEW,
                ));
            }
        }
    }
    Ok(())
}

// Native puts unscoped configuration and unscoped tracked payloads in the
// same namespace. Look through every parent, including ancestry excluded
// from the push range. An earlier tracked leaf makes a reused path ambiguous
// even when the outgoing manifest no longer declares that stream.
fn config_payload(
    read: &impl Fn(&[&str]) -> Result<Vec<u8>, Fail>,
    ancestry: &[u8],
    path: &str,
    manifests: &mut HashMap<String, Manifest>,
    saved: &mut HashMap<String, String>,
) -> Option<bool> {
    for ancestor in line(ancestry).split(|&b| b == b'\n') {
        let ancestor = parse_oid(ancestor)?;
        if !saved.contains_key(ancestor) {
            let output = read(&["ls-tree", "-z", "--full-tree", ancestor, "--", MANIFEST]).ok()?;
            let entry = Entry::parse(output.strip_suffix(b"\0")?)?;
            if entry.path != MANIFEST || entry.mode != "100644" {
                return None;
            }
            cache_manifest(read, manifests, entry.oid)?;
            saved.insert(ancestor.to_owned(), entry.oid.to_owned());
        }
        if manifests.get(saved.get(ancestor)?)?.tracks_config(path) {
            let output = read(&["ls-tree", "-z", "--full-tree", ancestor, "--", path]).ok()?;
            if !output.is_empty() {
                let entry = Entry::parse(output.strip_suffix(b"\0")?)?;
                if entry.path != path {
                    return None;
                }
                return Some(true);
            }
        }
    }
    Some(false)
}

fn cache_manifest(
    read: &impl Fn(&[&str]) -> Result<Vec<u8>, Fail>,
    manifests: &mut HashMap<String, Manifest>,
    oid: &str,
) -> Option<()> {
    if !manifests.contains_key(oid) {
        let body = blob(read, oid, MANIFEST_LIMIT)?;
        let decoded: Manifest = serde_json::from_slice(&body).ok()?;
        if decoded.format != 1
            || decoded.enrollment.iter().any(|entry| {
                !safe_path(&entry.path)
                    || !matches!(entry.path.split('/').next(), Some("config" | "home"))
            })
        {
            return None;
        }
        manifests.insert(oid.to_owned(), decoded);
    }
    Some(())
}

fn blob(
    read: &impl Fn(&[&str]) -> Result<Vec<u8>, Fail>,
    oid: &str,
    limit: usize,
) -> Option<Vec<u8>> {
    if read(&["cat-file", "-t", oid]).ok()? != b"blob\n" {
        return None;
    }
    let size = read(&["cat-file", "-s", oid]).ok()?;
    let size: usize = str::from_utf8(line(&size)).ok()?.parse().ok()?;
    if size > limit {
        return None;
    }
    let data = read(&["cat-file", "blob", oid]).ok()?;
    (data.len() == size).then_some(data)
}

/// Output that the audit's own commands would give, read ahead for a group of
/// checkpoints at once. Each Git process gets its whole input at the start.
/// Whatever Git does not answer plainly is left out, and the audit then runs
/// the command itself.
struct ReadAhead<'a, F> {
    feed: &'a F,
    trees: HashMap<String, Vec<u8>>,
    blobs: RefCell<Blobs>,
}

#[derive(Default)]
struct Blobs {
    /// The ID and size of each blob, in the order the audit reaches them.
    listed: Vec<(String, usize)>,
    positions: HashMap<String, usize>,
    /// The next few contents.
    loaded: HashMap<String, Vec<u8>>,
}

impl<'a, F: Fn(&[&str], &str) -> io::Result<Output>> ReadAhead<'a, F> {
    fn new(feed: &'a F, commits: &[&[u8]]) -> Self {
        let mut ahead = Self {
            feed,
            trees: HashMap::new(),
            blobs: RefCell::default(),
        };
        if let Some(blobs) = ahead.list_trees(commits) {
            ahead.blobs = RefCell::new(blobs);
        }
        ahead
    }

    fn answer(&self, args: &[&str]) -> Option<Vec<u8>> {
        let size = |oid: &str| {
            let blobs = self.blobs.borrow();
            Some(blobs.listed[*blobs.positions.get(oid)?].1)
        };
        match args {
            ["ls-tree", "-rz", "--full-tree", id, "--"] => self.trees.get(*id).cloned(),
            ["cat-file", "-t", oid] => size(oid).map(|_| b"blob\n".to_vec()),
            ["cat-file", "-s", oid] => size(oid).map(|size| format!("{size}\n").into_bytes()),
            ["cat-file", "blob", oid] => {
                let blobs = &mut *self.blobs.borrow_mut();
                if !blobs.loaded.contains_key(*oid) {
                    let from = *blobs.positions.get(*oid)?;
                    if blobs.listed[from].1 > READ_AHEAD_LIMIT {
                        return None;
                    }
                    match self.load(&blobs.listed[from..]) {
                        Some(loaded) => blobs.loaded = loaded,
                        None => *blobs = Blobs::default(),
                    }
                }
                blobs.loaded.remove(*oid)
            }
            _ => None,
        }
    }

    fn run(&self, args: &[&str], input: &str) -> Option<Vec<u8>> {
        let output = (self.feed)(args, input).ok()?;
        output.status.success().then_some(output.stdout)
    }

    /// Read the full listing of each checkpoint, and return the objects in them.
    /// Git lists a whole tree as its difference from the empty one, without
    /// looking at parents. Naming the trees through the commits makes it check
    /// both.
    fn list_trees(&mut self, commits: &[&[u8]]) -> Option<Blobs> {
        let ids: Vec<&str> = commits
            .iter()
            .map(|id| parse_oid(id))
            .collect::<Option<_>>()?;
        // Echo the checkpoint ID so a repeated or reordered reply cannot
        // substitute one checkpoint's tree for another.
        let input: String = ids
            .iter()
            .map(|id| format!("{id}^{{tree}} {id}\n"))
            .collect();
        let format = "--batch-check=%(rest) %(objectname) %(objecttype)";
        let output = self.run(&["cat-file", format], &input)?;
        let empty = if ids[0].len() == 40 {
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        } else {
            "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"
        };
        let mut lines = output.strip_suffix(b"\n")?.split(|&b| b == b'\n');
        let mut pairs = Vec::new();
        for id in &ids {
            let (found, tree) = split_byte(lines.next()?, b' ')?;
            let root = parse_oid(tree.strip_suffix(b" tree")?)?;
            if found != id.as_bytes() || root.len() != empty.len() {
                return None;
            }
            pairs.push(format!("{empty} {root}\n"));
        }
        if lines.next().is_some() {
            return None;
        }
        // A listing has no record count. Require one last, empty comparison
        // so a short read at a record boundary cannot hide the final paths.
        let end = format!("{empty} {empty}\n");
        let mut input = pairs.concat();
        input.push_str(&end);
        let output = self.run(
            &[
                "diff-tree",
                "--stdin",
                "-r",
                "-z",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "--no-relative",
                "--ignore-submodules=none",
            ],
            &input,
        )?;
        let mut rest = &output[..];
        let mut trees = HashMap::new();
        let mut oids = Vec::new();
        let mut limits = HashMap::new();
        for (id, pair) in ids.iter().zip(&pairs) {
            rest = rest.strip_prefix(pair.as_bytes())?;
            let mut listing = Vec::new();
            while let Some(record) = rest.strip_prefix(b":000000 ") {
                let (header, after) = split_byte(record, 0)?;
                let (path, after) = split_byte(after, 0)?;
                let fields: Vec<&str> = str::from_utf8(header).ok()?.split(' ').collect();
                let [mode, old, oid, "A"] = fields[..] else {
                    return None;
                };
                if old.len() != empty.len()
                    || !old.bytes().all(|b| b == b'0')
                    || oid.len() != empty.len()
                    || parse_oid(oid.as_bytes()).is_none()
                {
                    return None;
                }
                let kind = if mode == "160000" { "commit" } else { "blob" };
                listing.extend_from_slice(format!("{mode} {kind} {oid}\t").as_bytes());
                listing.extend_from_slice(path);
                listing.push(0);
                // A blob may have several names. Only read ahead if it fits
                // every use, including those in later checkpoints.
                let limit = match path {
                    p if p == MARKER.as_bytes() => MARKER_LIMIT,
                    p if p == MANIFEST.as_bytes() => MANIFEST_LIMIT,
                    _ => PAYLOAD_LIMIT,
                };
                let bound = limits.entry(oid).or_insert_with(|| {
                    oids.push(oid);
                    limit
                });
                *bound = (*bound).min(limit);
                rest = after;
            }
            trees.insert((*id).to_owned(), listing);
        }
        if rest != end.as_bytes() {
            return None;
        }
        self.trees = trees;
        self.list_blobs(&oids, &limits)
    }

    fn list_blobs(&self, oids: &[&str], limits: &HashMap<&str, usize>) -> Option<Blobs> {
        let format = "--batch-check=%(objectname) %(objecttype) %(objectsize)";
        let output = self.run(&["cat-file", format], &(oids.join("\n") + "\n"))?;
        let mut blobs = Blobs::default();
        let mut lines = output.strip_suffix(b"\n")?.split(|&b| b == b'\n');
        for &oid in oids {
            let line = str::from_utf8(lines.next()?).ok()?;
            let (found, object) = line.split_once(' ')?;
            if found != oid {
                return None;
            }
            let Some(size) = object.strip_prefix("blob ") else {
                continue;
            };
            let size = size.parse().ok()?;
            if size <= *limits.get(oid)? {
                blobs.positions.insert(oid.to_owned(), blobs.listed.len());
                blobs.listed.push((oid.to_owned(), size));
            }
        }
        lines.next().is_none().then_some(blobs)
    }

    /// The contents of the first few of these blobs.
    fn load(&self, blobs: &[(String, usize)]) -> Option<HashMap<String, Vec<u8>>> {
        let mut remaining = READ_AHEAD_LIMIT;
        let blobs: Vec<_> = blobs
            .iter()
            .take_while(|(_, size)| {
                if *size > remaining {
                    return false;
                }
                remaining -= *size;
                true
            })
            .collect();
        let input: String = blobs.iter().map(|(oid, _)| format!("{oid}\n")).collect();
        let output = self.run(&["cat-file", "--batch"], &input)?;
        let mut rest = &output[..];
        let mut loaded = HashMap::new();
        for (oid, size) in blobs {
            rest = rest.strip_prefix(format!("{oid} blob {size}\n").as_bytes())?;
            let (data, after) = rest.split_at_checked(*size)?;
            rest = after.strip_prefix(b"\n")?;
            loaded.insert(oid.clone(), data.to_vec());
        }
        rest.is_empty().then_some(loaded)
    }
}

struct Entry<'a> {
    mode: &'a str,
    oid: &'a str,
    path: &'a str,
}

impl<'a> Entry<'a> {
    fn parse(record: &'a [u8]) -> Option<Self> {
        let (header, path) = split_byte(record, b'\t')?;
        let mut fields = str::from_utf8(header).ok()?.split(' ');
        let mode = fields.next()?;
        let kind = fields.next()?;
        let oid = parse_oid(fields.next()?.as_bytes())?;
        let path = str::from_utf8(path).ok()?;
        (fields.next().is_none()
            && safe_path(path)
            && matches!((kind, mode), ("blob", "100644" | "100755" | "120000")))
        .then_some(Self { mode, oid, path })
    }
}

pub(super) fn safe_path(path: &str) -> bool {
    path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && !part.eq_ignore_ascii_case(".git")
            && !part.contains(['\\', ':'])
            && !part.chars().any(char::is_control)
    })
}

#[derive(Deserialize)]
struct Manifest {
    format: u32,
    enrollment: Vec<Enrollment>,
    #[serde(rename = "exclude")]
    _exclude: Vec<String>,
    #[serde(rename = "recipients")]
    _recipients: Vec<String>,
    #[serde(rename = "permissions")]
    _permissions: HashMap<String, u32>,
}

#[derive(Deserialize)]
struct Enrollment {
    path: String,
    #[serde(rename = "autosave")]
    _autosave: bool,
    #[serde(rename = "encrypt")]
    _encrypt: bool,
    variants: Vec<serde_json::Map<String, serde_json::Value>>,
}

impl Manifest {
    fn tracks_config(&self, path: &str) -> bool {
        self.enrollment.iter().any(|entry| {
            entry.variants.is_empty()
                && (path == entry.path
                    || path
                        .strip_prefix(&entry.path)
                        .is_some_and(|rest| rest.starts_with('/')))
        })
    }
}

// Mise v1 writes a named four-field MessagePack map with a binary age file.
// Validate its exact shape and path; a magic prefix alone proves nothing.
fn encrypted_file(data: &[u8], path: &str) -> bool {
    let Some(mut fields) = data
        .strip_prefix(MAGIC)
        .and_then(|data| data.strip_prefix(&[0x84]))
    else {
        return false;
    };
    let mut valid = 0;
    for _ in 0..4 {
        let Some(key) = messagepack_string(&mut fields) else {
            return false;
        };
        let value = if key == b"ciphertext" {
            messagepack_binary(&mut fields)
        } else {
            messagepack_string(&mut fields)
        };
        let Some(value) = value else {
            return false;
        };
        let field = match key {
            b"path" if value == path.as_bytes() => 1,
            b"mode" if matches!(value, b"100644" | b"100755" | b"120000") => 2,
            b"scheme" if value.len() == 64 && value.iter().all(u8::is_ascii_hexdigit) => 4,
            b"ciphertext" if age_file(value) => 8,
            _ => return false,
        };
        valid |= field;
    }
    valid == 15 && fields.is_empty()
}

/// The bytes of a string value. Callers check any UTF-8 they need.
pub(super) fn messagepack_string<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (&tag, rest) = input.split_first()?;
    if let 0xa0..=0xbf = tag {
        let (value, rest) = rest.split_at_checked(usize::from(tag & 31))?;
        *input = rest;
        return Some(value);
    }
    messagepack_sized(input, [0xd9, 0xda, 0xdb])
}

pub(super) fn messagepack_binary<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    messagepack_sized(input, [0xc4, 0xc5, 0xc6])
}

// The three tags announce a big-endian length of one, two or four bytes.
fn messagepack_sized<'a>(input: &mut &'a [u8], tags: [u8; 3]) -> Option<&'a [u8]> {
    let (tag, rest) = input.split_first()?;
    let width = 1 << tags.iter().position(|known| known == tag)?;
    let (size, rest) = rest.split_at_checked(width)?;
    let size = size
        .iter()
        .fold(0, |size, &byte| size << 8 | usize::from(byte));
    let (value, rest) = rest.split_at_checked(size)?;
    *input = rest;
    Some(value)
}

// Structural validation only. Without the recipient keys we cannot
// authenticate the header, verify the payload or prove who can decrypt it.
pub(super) fn age_file(bytes: &[u8]) -> bool {
    let Some(mut bytes) = bytes.strip_prefix(b"age-encryption.org/v1\n") else {
        return false;
    };
    let mut stanzas = 0;
    while let Some((line, rest)) = split_byte(bytes, b'\n') {
        if let Some(mac) = line.strip_prefix(b"--- ") {
            // The nonce occupies 16 bytes. Each full 64 KiB chunk and the
            // final chunk have a 16-byte tag. Mise encrypts a nonempty body.
            let payload = rest.len().saturating_sub(16);
            let final_chunk = payload % (64 * 1024 + 16);
            return stanzas > 0
                && mac.len() == 43
                && raw_base64(mac)
                && payload > 16
                && (final_chunk == 0 || final_chunk > 16);
        }
        let Some(args) = line.strip_prefix(b"-> ") else {
            return false;
        };
        if args
            .split(|&b| b == b' ')
            .any(|arg| arg.is_empty() || !arg.iter().all(|b| (b'!'..=b'~').contains(b)))
        {
            return false;
        }
        let mut fields = args.split(|&b| b == b' ');
        let kind = fields.next().unwrap_or_default();
        match kind {
            b"scrypt"
                if stanzas != 0
                    || !fields
                        .next()
                        .is_some_and(|salt| salt.len() == 22 && raw_base64(salt))
                    || !fields.next().is_some_and(scrypt_work_factor)
                    || fields.next().is_some() =>
            {
                return false;
            }
            b"X25519" if !fields.next().is_some_and(base64_32) || fields.next().is_some() => {
                return false;
            }
            b"ssh-ed25519"
                if !fields.next().is_some_and(ssh_tag)
                    || !fields.next().is_some_and(base64_32)
                    || fields.next().is_some() =>
            {
                return false;
            }
            b"ssh-rsa" if !fields.next().is_some_and(ssh_tag) || fields.next().is_some() => {
                return false;
            }
            _ => {}
        }
        stanzas += 1;
        bytes = rest;
        let mut wrapped = 0;
        loop {
            let Some((body, rest)) = split_byte(bytes, b'\n') else {
                return false;
            };
            if body.len() > 64 || !raw_base64(body) {
                return false;
            }
            wrapped += body.len() * 3 / 4;
            bytes = rest;
            if body.len() < 64 {
                break;
            }
        }
        match kind {
            // A passphrase stanza must be the sole recipient in the header.
            b"scrypt" if wrapped != 32 || !bytes.starts_with(b"--- ") => return false,
            b"X25519" | b"ssh-ed25519" if wrapped != 32 => return false,
            // The supported producers require RSA moduli of at least 2048 bits.
            // This header contains only a tag, so the exact size is unknown.
            b"ssh-rsa" if wrapped < 256 => return false,
            _ => {}
        }
    }
    false
}

fn scrypt_work_factor(bytes: &[u8]) -> bool {
    matches!(bytes, [b'1'..=b'9', rest @ ..] if rest.iter().all(u8::is_ascii_digit))
}

fn ssh_tag(bytes: &[u8]) -> bool {
    bytes.len() == 6 && raw_base64(bytes)
}

fn base64_32(bytes: &[u8]) -> bool {
    bytes.len() == 43 && raw_base64(bytes)
}

fn raw_base64(bytes: &[u8]) -> bool {
    let digits = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    if !bytes.iter().all(|byte| digits.contains(byte)) {
        return false;
    }
    match bytes.len() % 4 {
        0 => true,
        2 => bytes.last().is_some_and(|byte| b"AQgw".contains(byte)),
        3 => bytes
            .last()
            .is_some_and(|byte| b"AEIMQUYcgkosw048".contains(byte)),
        _ => false,
    }
}
