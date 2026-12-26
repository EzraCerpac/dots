//! The checkpoints a push adds to the destination host branch are the unit of
//! inspection. Current enrollment cannot account for a path removed from it.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Command, Output};
use std::str;

use serde::Deserialize;

use crate::{Fail, config::RepoSetting};

const LOCAL: &str = "refs/heads/main";
const MARKER: &str = ".mise-history/format.toml";
const MANIFEST: &str = ".mise-history/manifest.json";
const PAYLOAD_LIMIT: usize = 256 * 1024 * 1024;
const ORDINARY_DEPTH: usize = 64;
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
/// `converse` starts the same local git with its input and output connected.
pub(super) fn preflight<C: Conversation>(
    run_git: impl Fn(&[&str], GitAccess<'_>) -> Result<Output, Fail>,
    converse: impl Fn(&[&str]) -> Result<C, Fail>,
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
        audit(&read, &converse, local, known_remote)?;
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

fn audit<C: Conversation>(
    read: &impl Fn(&[&str]) -> Result<Vec<u8>, Fail>,
    converse: &impl Fn(&[&str]) -> Result<C, Fail>,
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
    let stalled = Cell::new(false);
    let refuse = |diagnostic: String| {
        if stalled.get() {
            return refusal(
                "git stopped answering while dots read the saved history",
                "Check that any git wrapper on PATH passes on each reply of git cat-file --batch at once, then retry backup",
            );
        }
        refusal(diagnostic, REVIEW)
    };
    let mut objects = Objects {
        read,
        converse,
        batch: None,
        lookups: false,
        stalled: &stalled,
    };
    let mut ancestry: Option<Ancestry> = None;
    let mut manifests = HashMap::new();
    let mut saved_manifests = HashMap::new();
    let mut markers = HashSet::new();
    let mut checked = HashSet::new();
    for id in line(&commits).split(|&b| b == b'\n') {
        let id = parse_oid(id)
            .ok_or_else(|| refusal("could not enumerate the checkpoints to publish", REVIEW))?;
        let unverified = |path: &str| {
            refuse(format!(
                "cannot verify history path {path:?} in checkpoint {id}"
            ))
        };
        let tree = objects
            .ls_tree(id, None)
            .ok_or_else(|| unverified("<checkpoint tree>"))?;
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
            let body = objects
                .blob(marker.oid, 65536)
                .ok_or_else(|| unverified(MARKER))?;
            let format = str::from_utf8(&body)
                .ok()
                .and_then(|input| input.parse::<toml_edit::DocumentMut>().ok())
                .and_then(|doc| doc.get("format")?.as_integer());
            if format != Some(1) {
                return Err(unverified(MARKER));
            }
        }
        let manifest = metadata(MANIFEST)?;
        cache_manifest(&mut objects, &mut manifests, manifest.oid)
            .ok_or_else(|| unverified(MANIFEST))?;
        saved_manifests.insert(id.to_owned(), manifest.oid.to_owned());
        for entry in entries {
            let path = entry.path;
            let (root, _) = path.split_once('/').unwrap_or((path, ""));
            let (root, variant) = root
                .split_once('@')
                .map_or((root, None), |(root, variant)| (root, Some(variant)));
            match (root, variant) {
                _ if matches!(path, MARKER | MANIFEST) => continue,
                ("config", None) => {
                    if !ancestry
                        .as_ref()
                        .is_some_and(|all| all.positions.contains_key(id))
                    {
                        ancestry = objects.ancestry(local, id);
                    }
                    let ancestry = ancestry.as_mut().ok_or_else(|| unverified(path))?;
                    if !config_payload(
                        &mut objects,
                        ancestry,
                        id,
                        path,
                        &mut manifests,
                        &mut saved_manifests,
                    )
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
            let data = objects
                .blob(entry.oid, PAYLOAD_LIMIT)
                .ok_or_else(|| unverified(path))?;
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
    objects
        .finish()
        .ok_or_else(|| refuse("could not finish reading saved history".to_owned()))?;
    Ok(())
}

/// Every commit reachable from the tip it was read for.
pub(super) struct Ancestry {
    pub(super) commits: Vec<Commit>,
    positions: HashMap<String, usize>,
    /// For each config path, the commits it is known to be untracked in,
    /// through all of their ancestors.
    untracked: HashMap<String, Vec<bool>>,
}

pub(super) struct Commit {
    pub(super) id: String,
    pub(super) parents: Vec<usize>,
    date: u64,
}

impl Ancestry {
    /// Read `git rev-list --timestamp --parents`.
    pub(super) fn parse(output: &[u8]) -> Option<Self> {
        let records: Vec<(u64, Vec<&str>)> = line(output)
            .split(|&b| b == b'\n')
            .map(|line| {
                let (date, ids) = split_byte(line, b' ')?;
                let ids = ids.split(|&b| b == b' ').map(parse_oid);
                Some((
                    str::from_utf8(date).ok()?.parse().ok()?,
                    ids.collect::<Option<_>>()?,
                ))
            })
            .collect::<Option<_>>()?;
        let positions: HashMap<_, _> = records
            .iter()
            .enumerate()
            .map(|(at, (_, ids))| (ids[0].to_owned(), at))
            .collect();
        let commits = records
            .iter()
            .map(|(date, ids)| {
                Some(Commit {
                    id: ids[0].to_owned(),
                    parents: ids[1..]
                        .iter()
                        .map(|id| positions.get(*id).copied())
                        .collect::<Option<_>>()?,
                    date: *date,
                })
            })
            .collect::<Option<_>>()?;
        Some(Self {
            commits,
            positions,
            untracked: HashMap::new(),
        })
    }
}

/// Visits ancestors in the order of a plain `git rev-list ID`: the latest
/// commit date first, and equal dates in the order they were reached.
#[derive(Default)]
pub(super) struct Walk {
    pending: BinaryHeap<(u64, Reverse<usize>, usize)>,
    reached: HashSet<usize>,
}

impl Walk {
    pub(super) fn reach(&mut self, commits: &[Commit], at: usize) {
        if self.reached.insert(at) {
            let order = Reverse(self.reached.len());
            self.pending.push((commits[at].date, order, at));
        }
    }

    pub(super) fn next(&mut self) -> Option<usize> {
        self.pending.pop().map(|(_, _, at)| at)
    }
}

// Native puts unscoped configuration and unscoped tracked payloads in the
// same namespace. Look through every parent, including ancestry excluded
// from the push range. An earlier tracked leaf makes a reused path ambiguous
// even when the outgoing manifest no longer declares that stream.
fn config_payload<R, V, C>(
    objects: &mut Objects<'_, R, V, C>,
    ancestry: &mut Ancestry,
    checkpoint: &str,
    path: &str,
    manifests: &mut HashMap<String, Manifest>,
    saved: &mut HashMap<String, String>,
) -> Option<bool>
where
    R: Fn(&[&str]) -> Result<Vec<u8>, Fail>,
    V: Fn(&[&str]) -> Result<C, Fail>,
    C: Conversation,
{
    let untracked = ancestry
        .untracked
        .entry(path.to_owned())
        .or_insert_with(|| vec![false; ancestry.commits.len()]);
    let commits = &ancestry.commits;
    let mut walk = Walk::default();
    walk.reach(commits, *ancestry.positions.get(checkpoint)?);
    let mut visited = Vec::new();
    while let Some(at) = walk.next() {
        // Skipping these leaves the order of all others as it was.
        if untracked[at] {
            continue;
        }
        let Commit {
            id: ancestor,
            parents,
            ..
        } = &commits[at];
        if !saved.contains_key(ancestor) {
            let output = objects.ls_tree(ancestor, Some(MANIFEST))?;
            let entry = Entry::parse(output.strip_suffix(b"\0")?)?;
            if entry.path != MANIFEST || entry.mode != "100644" {
                return None;
            }
            cache_manifest(objects, manifests, entry.oid)?;
            saved.insert(ancestor.clone(), entry.oid.to_owned());
        }
        if manifests.get(saved.get(ancestor)?)?.tracks_config(path) {
            let output = objects.ls_tree(ancestor, Some(path))?;
            if !output.is_empty() {
                let entry = Entry::parse(output.strip_suffix(b"\0")?)?;
                if entry.path != path {
                    return None;
                }
                return Some(true);
            }
        }
        visited.push(at);
        for &parent in parents {
            walk.reach(commits, parent);
        }
    }
    for at in visited {
        untracked[at] = true;
    }
    Some(false)
}

fn cache_manifest<R, V, C>(
    objects: &mut Objects<'_, R, V, C>,
    manifests: &mut HashMap<String, Manifest>,
    oid: &str,
) -> Option<()>
where
    R: Fn(&[&str]) -> Result<Vec<u8>, Fail>,
    V: Fn(&[&str]) -> Result<C, Fail>,
    C: Conversation,
{
    if !manifests.contains_key(oid) {
        let body = objects.blob(oid, 4 * 1024 * 1024)?;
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

/// A running command that answers each request before it gets the next.
pub(super) trait Conversation: Read + Write {
    /// Close the input and report whether the command then ended cleanly,
    /// without further output.
    fn finish(self) -> io::Result<bool>;
}

/// Reads saved objects through one `git cat-file --batch`, which is never left
/// open while another Git command runs.
///
/// The batch lists only plainly ordinary trees. For anything else, Git's own
/// `ls-tree` decides what a checkpoint holds, or refuses it.
struct Objects<'a, R, V, C> {
    read: &'a R,
    converse: &'a V,
    batch: Option<BufReader<C>>,
    /// Whether Git has accepted a path lookup in this environment.
    lookups: bool,
    /// Set once the batch has missed a deadline.
    stalled: &'a Cell<bool>,
}

impl<R, V, C> Objects<'_, R, V, C>
where
    R: Fn(&[&str]) -> Result<Vec<u8>, Fail>,
    V: Fn(&[&str]) -> Result<C, Fail>,
    C: Conversation,
{
    /// End the batch. Output past the last reply, some of it perhaps already
    /// buffered, or an abnormal exit makes all it said doubtful.
    fn finish(&mut self) -> Option<()> {
        self.batch
            .take()
            .is_none_or(|batch| {
                batch.buffer().is_empty() && self.reply(batch.into_inner().finish()) == Some(true)
            })
            .then_some(())
    }

    fn reply<T>(&self, result: io::Result<T>) -> Option<T> {
        result
            .inspect_err(|error| {
                if error.kind() == io::ErrorKind::TimedOut {
                    self.stalled.set(true);
                }
            })
            .ok()
    }

    fn git(&mut self, args: &[&str]) -> Option<Vec<u8>> {
        self.finish()?;
        (self.read)(args).ok()
    }

    /// One walk from `local` serves every checkpoint, unless the store lacks
    /// a commit that this one does not reach.
    fn ancestry(&mut self, local: &str, checkpoint: &str) -> Option<Ancestry> {
        self.finish()?;
        [local, checkpoint].iter().find_map(|tip| {
            let args = ["rev-list", "--timestamp", "--parents", tip, "--"];
            Ancestry::parse(&(self.read)(&args).ok()?)
        })
    }

    /// Ask for one object, and return its ID, type and size, or None if there
    /// is none. Its content follows. After an error the batch is out of step,
    /// so the caller must refuse.
    fn request(&mut self, name: &str) -> io::Result<Option<(String, String, usize)>> {
        let unexpected = || io::Error::other("unexpected reply from git cat-file");
        if self.batch.is_none() {
            let batch = (self.converse)(&["cat-file", "--batch"]).map_err(io::Error::other)?;
            self.batch = Some(BufReader::new(batch));
        }
        let batch = self.batch.as_mut().unwrap();
        batch.get_mut().write_all(format!("{name}\n").as_bytes())?;
        let mut header = Vec::new();
        batch.take(256).read_until(b'\n', &mut header)?;
        let header = header
            .strip_suffix(b"\n")
            .and_then(|header| str::from_utf8(header).ok())
            .ok_or_else(unexpected)?;
        if header.strip_suffix(" missing") == Some(name) {
            return Ok(None);
        }
        let mut fields = header.split(' ');
        let mut parse = || {
            let oid = parse_oid(fields.next()?.as_bytes())?.to_owned();
            let kind = fields.next()?.to_owned();
            let size = fields.next()?.parse().ok()?;
            fields.next().is_none().then_some((oid, kind, size))
        };
        parse().ok_or_else(unexpected).map(Some)
    }

    /// Read the content that follows a header, and keep up to `limit` bytes.
    fn content(&mut self, size: usize, limit: usize) -> io::Result<Option<Vec<u8>>> {
        let batch = self.batch.as_mut().unwrap();
        let mut content = batch.by_ref().take(size as u64);
        let mut data = None;
        let count = if size <= limit {
            let data = data.insert(Vec::with_capacity(size));
            content.read_to_end(data)? as u64
        } else {
            io::copy(&mut content, &mut io::sink())?
        };
        let mut end = [0];
        batch.read_exact(&mut end)?;
        if count != size as u64 || end != *b"\n" {
            return Err(io::Error::other("truncated reply from git cat-file"));
        }
        Ok(data)
    }

    /// Check the type and size before buffering any content.
    fn blob(&mut self, oid: &str, limit: usize) -> Option<Vec<u8>> {
        let reply = self.request(oid);
        let (found, kind, size) = self.reply(reply)??;
        if found != oid || kind != "blob" || size > limit {
            return None;
        }
        let content = self.content(size, limit);
        self.reply(content)?
    }

    fn tree(&mut self, name: &str) -> io::Result<Option<(String, Vec<u8>)>> {
        let Some((oid, kind, size)) = self.request(name)? else {
            return Ok(None);
        };
        // Read past an unusable reply, so that the batch can still finish.
        let limit = if kind == "tree" { PAYLOAD_LIMIT } else { 0 };
        let data = self.content(size, limit)?;
        Ok(data.filter(|_| kind == "tree").map(|data| (oid, data)))
    }

    /// The output of `git ls-tree -rz --full-tree COMMIT --`, or without `-r`
    /// for `only` one path.
    fn ls_tree(&mut self, commit: &str, only: Option<&str>) -> Option<Vec<u8>> {
        // Git may normalize a path argument that is not ASCII. The first
        // lookup goes to Git because its environment can forbid them all.
        if only.is_none_or(|path| self.lookups && path.is_ascii()) {
            let output = self.list(commit, only.map(str::as_bytes));
            if let Some(output) = self.reply(output)? {
                return Some(output);
            }
        }
        let Some(path) = only else {
            return self.git(&["ls-tree", "-rz", "--full-tree", commit, "--"]);
        };
        let output = self.git(&["ls-tree", "-z", "--full-tree", commit, "--", path])?;
        self.lookups = true;
        Some(output)
    }

    /// `ls_tree` from the batch, or None if any tree on the way is unusual.
    fn list(&mut self, commit: &str, only: Option<&[u8]>) -> io::Result<Option<Vec<u8>>> {
        // Peeling makes Git verify the hashes of the commit and its tree.
        let Some((oid, root)) = self.tree(&format!("{commit}^{{tree}}"))? else {
            return Ok(None);
        };
        let mut output = Vec::new();
        let mut path = Vec::new();
        let mut open = vec![OpenTree::new(root, 0)];
        while let Some(tree) = open.last_mut() {
            path.truncate(tree.path);
            if tree.read == tree.data.len() {
                open.pop();
                continue;
            }
            let Some((mode, kind, name, id)) = tree.next(oid.len() / 2) else {
                return Ok(None);
            };
            path.extend_from_slice(name);
            let below = only.is_none_or(|only| {
                only.strip_prefix(&path[..])
                    .is_some_and(|rest| rest.starts_with(b"/"))
            });
            if kind == "tree" && below {
                // Git enforces core.maxTreeDepth on any deeper tree. A limit
                // configured below this one is not noticed.
                if open.len() > ORDINARY_DEPTH {
                    return Ok(None);
                }
                path.push(b'/');
                match self.tree(&id)? {
                    Some((found, data)) if found == id => {
                        open.push(OpenTree::new(data, path.len()));
                    }
                    _ => return Ok(None),
                }
            } else if only.is_none_or(|only| only == path) {
                output.extend_from_slice(format!("{mode} {kind} {id}\t").as_bytes());
                output.extend_from_slice(&path);
                output.push(0);
            }
        }
        Ok(Some(output))
    }
}

struct OpenTree {
    data: Vec<u8>,
    read: usize,
    /// The length of this tree's own path, with its slash.
    path: usize,
    /// The last entry's sort key.
    last: Vec<u8>,
}

impl OpenTree {
    fn new(data: Vec<u8>, path: usize) -> Self {
        Self {
            data,
            read: 0,
            path,
            last: Vec::new(),
        }
    }

    /// The next entry, in the form and order that Git itself writes. None
    /// leaves any other spelling to Git: its lookups depend on the order.
    fn next(&mut self, oid_size: usize) -> Option<(&'static str, &'static str, &[u8], String)> {
        let (mode, rest) = split_byte(&self.data[self.read..], b' ')?;
        let (name, rest) = split_byte(rest, 0)?;
        let (oid, rest) = rest.split_at_checked(oid_size)?;
        let (mode, kind) = match mode {
            b"100644" => ("100644", "blob"),
            b"100755" => ("100755", "blob"),
            b"120000" => ("120000", "blob"),
            b"40000" => ("040000", "tree"),
            b"160000" => ("160000", "commit"),
            _ => return None,
        };
        let mut key = name.to_vec();
        key.push(if kind == "tree" { b'/' } else { 0 });
        if name.is_empty() || name.contains(&b'/') || key <= self.last {
            return None;
        }
        self.last = key;
        self.read = self.data.len() - rest.len();
        let oid = oid.iter().map(|byte| format!("{byte:02x}")).collect();
        Some((mode, kind, name, oid))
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
