use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, Seek, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::{Ctx, process::Cwd, run::Run};

pub(super) type Tree = BTreeMap<PathBuf, Entry>;

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub(super) struct Entry {
    pub mode: String,
    pub oid: String,
}

#[derive(Clone)]
pub(super) struct Git<'a> {
    ctx: &'a Ctx,
    cwd: PathBuf,
    index: Option<PathBuf>,
    run: Option<&'a Run<'a>>,
}

impl<'a> Git<'a> {
    pub fn new(ctx: &'a Ctx, cwd: &Path) -> Self {
        Self {
            ctx,
            cwd: cwd.into(),
            index: None,
            run: None,
        }
    }

    pub fn supervised(run: &'a Run<'a>) -> Self {
        let ctx = run.ctx();
        Self {
            run: Some(run),
            ..Self::new(ctx, ctx.root.path())
        }
    }

    pub fn at(&self, cwd: &Path) -> Self {
        Self {
            run: self.run,
            ..Self::new(self.ctx, cwd)
        }
    }

    pub fn indexed(&self, index: &Path) -> Self {
        Self {
            index: Some(index.into()),
            ..self.clone()
        }
    }

    pub fn root(&self) -> &Path {
        &self.cwd
    }

    pub fn check_cancelled(&self) -> io::Result<()> {
        if self.run.is_some_and(Run::cancelled) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    }

    pub fn command(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> io::Result<Command> {
        self.check_cancelled()?;
        // Checkout selection must be independent of the caller's Git overrides.
        // Keep the user's normal Git authentication environment.
        let mut cmd = self
            .ctx
            .command_with_profile("git", Cwd::Dir(&self.cwd), OsStr::new(""))
            .map_err(io::Error::other)?;
        for name in [
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_WORK_TREE",
            "GIT_NAMESPACE",
            "GIT_INDEX_FILE",
            "GIT_ATTR_SOURCE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_QUARANTINE_PATH",
            "GIT_CONFIG",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "GIT_PREFIX",
            "GIT_SHALLOW_FILE",
            "GIT_REPLACE_REF_BASE",
            "GIT_TRACE",
            "GIT_TRACE_PACKET",
            "GIT_TRACE_PACKFILE",
            "GIT_TRACE_CURL",
            "GIT_TRACE2",
            "GIT_TRACE2_EVENT",
            "GIT_TRACE2_PERF",
            "GIT_CURL_VERBOSE",
        ] {
            cmd.env_remove(name);
        }
        cmd.args(["-c", "protocol.ext.allow=never", "-c", "gc.auto=0"])
            .args(args)
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_GRAFT_FILE", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "/usr/bin/false")
            .env("SSH_ASKPASS", "/usr/bin/false")
            .env("GCM_INTERACTIVE", "Never")
            .stdin(Stdio::null());
        if let Some(index) = &self.index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        Ok(cmd)
    }

    pub fn output(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> io::Result<Output> {
        self.output_command(self.command(args)?)
    }

    pub fn output_command(&self, mut command: Command) -> io::Result<Output> {
        match self.run {
            Some(run) => run.probe(command),
            None => command.output(),
        }
    }

    pub fn output_with_stdin(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        input: Stdio,
    ) -> io::Result<Output> {
        let mut command = self.command(args)?;
        match self.run {
            Some(run) => run.probe_with_stdin(command, input),
            None => command.stdin(input).output(),
        }
    }

    pub fn get(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> io::Result<Vec<u8>> {
        checked(self.output(args)?)
    }

    pub fn text(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> io::Result<String> {
        let mut bytes = self.get(args)?;
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        String::from_utf8(bytes).map_err(io::Error::other)
    }

    pub fn file_path(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> io::Result<PathBuf> {
        let mut bytes = self.get(args)?;
        if bytes.pop() != Some(b'\n') || bytes.contains(&0) || bytes.is_empty() {
            return Err(invalid("invalid Git path"));
        }
        Ok(PathBuf::from(OsString::from_vec(bytes)))
    }

    pub fn id(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> io::Result<String> {
        oid(self.text(args)?.as_bytes())
    }

    pub fn commit(&self, tree: &str, parents: &[&str], message: &str) -> io::Result<String> {
        let git = || {
            let mut cmd = self.command(["-c", "commit.gpgSign=false"])?;
            cmd.env("LC_ALL", "C");
            Ok::<_, io::Error>(cmd)
        };
        let command = || {
            let mut cmd = git()?;
            cmd.args(["commit-tree", tree]);
            for parent in parents {
                cmd.args(["-p", parent]);
            }
            cmd.args(["-m", message]);
            Ok::<_, io::Error>(cmd)
        };
        let mut output = self.output_command(command()?)?;
        if !output.status.success()
            && identity_unknown(&first_stderr(&output))
            && self.text([
                "config",
                "--type=bool",
                "--default=false",
                "--get",
                "user.useConfigOnly",
            ])? == "false"
        {
            let mut cmd = command()?;
            crate::process::fill_commit_identity(&mut cmd, |ident, defaults| {
                let mut probe = git()?;
                probe.args(["var", ident]).envs(defaults.iter().copied());
                self.output_command(probe)
            })?;
            output = self.output_command(cmd)?;
        }
        oid(checked(output)?.trim_ascii())
    }

    /// Only resolved object IDs are stable across an external checkout change.
    pub fn tree_reusing<'t>(
        &self,
        revision: &str,
        known: &str,
        tree: &'t Tree,
    ) -> io::Result<Cow<'t, Tree>> {
        if revision == known {
            Ok(Cow::Borrowed(tree))
        } else {
            self.tree(revision).map(Cow::Owned)
        }
    }

    pub fn tree(&self, revision: &str) -> io::Result<Tree> {
        let output = self.get(["ls-tree", "-r", "-z", revision])?;
        let mut tree = Tree::new();
        for record in records(&output) {
            let (header, name) = split(record, b'\t')?;
            let mut fields = header.split(|b| *b == b' ');
            let mode = fields.next().ok_or_else(|| invalid("missing tree mode"))?;
            if !matches!(mode, b"100644" | b"100755" | b"120000" | b"160000") {
                return Err(invalid("unsupported tree mode"));
            }
            let _kind = fields.next().ok_or_else(|| invalid("missing tree kind"))?;
            let id = oid(fields
                .next()
                .ok_or_else(|| invalid("missing tree object"))?)?;
            tree.insert(
                relative(name)?,
                Entry {
                    mode: String::from_utf8_lossy(mode).into_owned(),
                    oid: id,
                },
            );
        }
        Ok(tree)
    }

    /// Pick the paths whose checkout is exactly their blob at `revision`.
    ///
    /// Git changes the bytes only through the attributes and settings below.
    /// Every value that is not known to be harmless counts as a conversion.
    pub fn unconverted(
        &self,
        revision: &str,
        mut paths: BTreeSet<PathBuf>,
    ) -> io::Result<BTreeSet<PathBuf>> {
        let settings = self.output([
            "config",
            "-z",
            "--get-regexp",
            r"^(core\.(autocrlf|eol)$|filter\.)",
        ])?;
        let harmless = match settings.status.code() {
            Some(1) if settings.stdout.is_empty() => true,
            _ => records(&checked(settings)?).all(harmless_setting),
        };
        if !harmless || paths.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut input = tempfile::tempfile()?;
        input.write_all(&nul_terminated(&paths))?;
        input.rewind()?;
        // With --all, Git omits a missing attribute. Asked for by name, it
        // reads the same as one with the value "unspecified".
        let attributes = checked(self.output_with_stdin(
            [
                &format!("--attr-source={revision}"),
                "check-attr",
                "--all",
                "-z",
                "--stdin",
            ],
            input.into(),
        )?)?;
        let mut rest = attributes.as_slice();
        let mut converted = BTreeSet::new();
        while !rest.is_empty() {
            let (path, after) = split(rest, 0)?;
            let (name, after) = split(after, 0)?;
            let (value, after) = split(after, 0)?;
            rest = after;
            let path = Path::new(OsStr::from_bytes(path));
            if !paths.contains(path) {
                return Err(invalid("unexpected Git attribute path"));
            }
            if matches!(name, b"filter" | b"ident" | b"working-tree-encoding")
                || (name == b"eol" && value != b"lf")
            {
                converted.insert(path);
            }
        }
        paths.retain(|path| !converted.contains(path.as_path()));
        Ok(paths)
    }

    pub fn ensure_dense_index(&self) -> io::Result<()> {
        let sparse = self.output(["config", "--type=bool", "--get", "core.sparseCheckout"])?;
        match (sparse.status.code(), sparse.stdout.as_slice()) {
            (Some(0), b"true\n") => return Err(invalid("sparse Git checkout")),
            (Some(0), b"false\n") | (Some(1), b"") => (),
            _ => return Err(invalid("could not verify Git sparse-checkout settings")),
        }
        // update-index --skip-worktree works independently of sparse checkout.
        let entries = self.get([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "--cached",
            "--sparse",
            "-t",
            "-z",
        ])?;
        if records(&entries).any(|entry| entry.starts_with(b"S ")) {
            return Err(invalid("Git index has skip-worktree entries"));
        }
        Ok(())
    }

    pub fn ancestor(&self, ancestor: &str, descendant: &str) -> io::Result<bool> {
        match self
            .output(["merge-base", "--is-ancestor", ancestor, descendant])?
            .status
            .code()
        {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(invalid("could not verify commit ancestry")),
        }
    }

    pub fn update_index(&self, input: &[u8]) -> io::Result<()> {
        let mut data = tempfile::tempfile()?;
        data.write_all(input)?;
        data.rewind()?;
        let output =
            self.output_with_stdin(["update-index", "-z", "--index-info"], Stdio::from(data))?;
        checked(output).map(drop)
    }
}

pub(super) fn relative(path: &[u8]) -> io::Result<PathBuf> {
    let path = PathBuf::from(OsStr::from_bytes(path));
    if path.as_os_str().is_empty() || path.components().any(|part| {
        !matches!(part, Component::Normal(name) if !name.as_bytes().eq_ignore_ascii_case(b".git"))
    }) {
        return Err(invalid("unsafe repository path"));
    }
    Ok(path)
}

pub(super) fn local(path: &Path) -> bool {
    let mut parts = path.components();
    let Some(Component::Normal(first)) = parts.next() else {
        return false;
    };
    // These root names can select the same on-disk file on macOS.
    let first = first.as_bytes().to_ascii_lowercase();
    matches!(
        first.as_slice(),
        b"miserc.toml" | b"config.local.toml" | b"mise.lock" | b"locks" | b".setup-state"
    ) || (first.starts_with(b"config.host-") && first.ends_with(b".toml"))
        || (first.starts_with(b"mise.") && first.ends_with(b".lock"))
        || (first == b"conf.d"
            && matches!(parts.next(), Some(Component::Normal(name))
                if name.as_bytes().eq_ignore_ascii_case(b"00-dots-manager.toml")))
}

pub(super) fn oid(raw: &[u8]) -> io::Result<String> {
    if matches!(raw.len(), 40 | 64)
        && raw
            .iter()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        Ok(String::from_utf8_lossy(raw).into_owned())
    } else {
        Err(invalid("invalid object ID"))
    }
}

fn nul_terminated(paths: &BTreeSet<PathBuf>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for path in paths {
        bytes.extend_from_slice(path.as_os_str().as_bytes());
        bytes.push(0);
    }
    bytes
}

/// A malformed filter setting makes Git refuse even files without a filter.
fn harmless_setting(row: &[u8]) -> bool {
    let Ok((key, value)) = split(row, b'\n') else {
        return false;
    };
    match key {
        b"core.autocrlf" => matches!(value, b"false" | b"input"),
        b"core.eol" => matches!(value, b"lf" | b"native"),
        _ => !key.ends_with(b".required") || matches!(value, b"true" | b"false"),
    }
}

pub(super) fn records(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output.split(|b| *b == 0).filter(|row| !row.is_empty())
}

pub(super) fn split(input: &[u8], delimiter: u8) -> io::Result<(&[u8], &[u8])> {
    let position = input
        .iter()
        .position(|b| *b == delimiter)
        .ok_or_else(|| invalid("invalid Git output"))?;
    Ok((&input[..position], &input[position + 1..]))
}

pub(super) fn checked(output: Output) -> io::Result<Vec<u8>> {
    if output.status.success() {
        Ok(output.stdout)
    } else {
        let reason = first_stderr(&output);
        if reason.is_empty() {
            Err(invalid("Git subprocess did not succeed"))
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidData, reason))
        }
    }
}

fn first_stderr(output: &Output) -> String {
    let line = output
        .stderr
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default();
    // Strip userinfo before truncating: the separating @ can be beyond byte 512.
    let text = String::from_utf8_lossy(line);
    let mut pieces = text.split("://");
    let mut safe = pieces.next().unwrap_or_default().to_owned();
    for piece in pieces {
        let end = piece
            .find(['/', '?', '#', ' ', '\t', '\r'])
            .unwrap_or(piece.len());
        let start = piece[..end].rfind('@').map_or(0, |at| at + 1);
        safe.push_str("://");
        safe.push_str(&piece[start..]);
    }
    let line = safe.as_bytes();
    String::from_utf8_lossy(&line[..line.len().min(512)])
        .trim_end()
        .to_owned()
}

pub(super) fn identity_unknown(reason: &str) -> bool {
    matches!(
        reason,
        "Author identity unknown" | "Committer identity unknown"
    )
}

pub(super) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn index_row(buf: &mut Vec<u8>, path: &Path, entry: Option<&Entry>, oid_len: usize) {
    match entry {
        Some(entry) => write!(buf, "{} {}\t", entry.mode, entry.oid).unwrap(),
        None => write!(buf, "0 {}\t", "0".repeat(oid_len)).unwrap(),
    }
    buf.extend_from_slice(path.as_os_str().as_bytes());
    buf.push(0);
}

pub(super) fn repository_dirs(git: &Git<'_>) -> io::Result<(PathBuf, PathBuf)> {
    let root = git
        .file_path(["rev-parse", "--show-toplevel"])?
        .canonicalize()?;
    if root != git.root() {
        return Err(invalid("configuration must be a Git checkout root"));
    }
    Ok((
        git.file_path(["rev-parse", "--absolute-git-dir"])?
            .canonicalize()?,
        git.file_path(["rev-parse", "--path-format=absolute", "--git-common-dir"])?
            .canonicalize()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Root;
    use crate::run::Sink;
    use crate::sync::guard::Image;
    use crate::sync::remote::{self, Origin, PushError};
    use crate::sync::tests::{fixture_commit, git_fixture};
    use crate::{Env, Flags};
    use nix::libc;
    use std::ffi::CString;
    use std::fs::{self, File, OpenOptions};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::time::{Duration, Instant};

    #[test]
    fn unconverted_files_are_checked_out_as_their_raw_blobs() {
        let (_world, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        for driver in ["up", "set", "unset", "unspecified"] {
            git.get(["config", &format!("filter.{driver}.smudge"), "tr a-z A-Z"])
                .unwrap();
        }
        let attributes = "[attr]loud filter=up\n[attr]wide working-tree-encoding=UTF-16LE\n\
            filter-named filter=up\nfilter-unspecified filter=unspecified\nfilter-set filter\n\
            filter-unset -filter\nfilter-empty filter=\nfilter-macro loud\nfilter-none filter=absent\n\
            ident-set ident\nident-unset -ident\nwide-named working-tree-encoding=UTF-16BE\n\
            wide-macro wide\nwide-set working-tree-encoding\nwide-utf8 working-tree-encoding=UTF-8\n\
            eol-crlf eol=crlf\neol-text text eol=crlf\neol-other eol=other\n\
            raw-cleared filter=up ident eol=crlf\nraw-cleared !filter !ident !eol\n\
            raw-lf text=auto eol=lf\nraw-auto text=auto\nraw-text text\nraw-binary binary\n\
            raw-crlf crlf\nraw-input crlf=input\nraw-legacy-auto crlf=auto\nraw-merge merge=union diff=x\n";
        let mut names: Vec<Vec<u8>> = attributes
            .lines()
            .filter(|line| !line.starts_with("[attr]"))
            .map(|line| line.split(' ').next().unwrap().into())
            .collect();
        names.extend(
            [
                b"raw-plain".as_slice(),
                b" raw space",
                b"\traw tab",
                b"raw\nline",
                b"raw\xffbytes",
                b"\"raw\"",
                b"-raw",
                b"nested/filter",
            ]
            .map(Vec::from),
        );
        let blob = |bytes: &[u8]| {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(bytes).unwrap();
            file.rewind().unwrap();
            let output = git.output_with_stdin(["hash-object", "-w", "--stdin"], file.into());
            oid(checked(output.unwrap()).unwrap().trim_ascii()).unwrap()
        };
        // Use the index, because APFS refuses some of these names.
        let mut rows = Vec::new();
        let mut row = |path: &[u8], bytes: &[u8]| {
            let entry = Entry {
                mode: "100755".into(),
                oid: blob(bytes),
            };
            index_row(
                &mut rows,
                Path::new(OsStr::from_bytes(path)),
                Some(&entry),
                40,
            );
        };
        row(b".gitattributes", attributes.as_bytes());
        row(b"nested/.gitattributes", b"* filter=up\n");
        for name in &names {
            row(name, b"$Id$\nplain text\n");
        }
        git.update_index(&rows).unwrap();
        let revision = fixture_commit(&git, "odd attributes");
        let tree = git.tree(&revision).unwrap();
        let pick = || {
            git.unconverted(&revision, tree.keys().cloned().collect())
                .unwrap()
        };
        let expected: BTreeSet<PathBuf> = tree
            .keys()
            .filter(|path| {
                let name = path.as_os_str().as_bytes();
                name.windows(3).any(|part| part == b"raw")
                    || matches!(name, b".gitattributes" | b"config.toml")
            })
            .cloned()
            .collect();

        for setting in [
            None,
            Some(("core.autocrlf", "input")),
            Some(("core.autocrlf", "false")),
            Some(("core.eol", "native")),
            Some(("core.eol", "lf")),
        ] {
            if let Some((key, value)) = setting {
                git.get(["config", key, value]).unwrap();
            }
            assert_eq!(pick(), expected, "{setting:?}");
            for path in &expected {
                let entry = Some(&tree[path]);
                assert!(
                    Image::checkout(&git, &revision, path, entry).unwrap()
                        == Image::from_git(&git, entry).unwrap(),
                    "{setting:?} {path:?}"
                );
            }
        }
        for (key, value) in [
            ("core.autocrlf", "true"),
            ("core.autocrlf", "yes"),
            ("core.eol", "crlf"),
            ("core.eol", "CRLF"),
            ("filter.other.required", "nonsense"),
        ] {
            git.get(["config", key, value]).unwrap();
            assert!(pick().is_empty(), "{key}={value}");
            git.get(["config", "--unset", key]).unwrap();
        }
        assert!(!pick().is_empty());
        let config = git.root().join(".git/config");
        let mut file = OpenOptions::new().append(true).open(config).unwrap();
        file.write_all(b"[filter \"other\"]\n\tsmudge\n").unwrap();
        assert!(pick().is_empty(), "a filter command without a value");
    }

    const MODE: &str = "DOTS_TEST_SYNC_NETWORK_MODE";
    const FIFO: &str = "DOTS_TEST_SYNC_HOOK_FIFO";
    const CLEANUP: &str = "DOTS_TEST_SYNC_HOOK_CLEANUP";

    fn hook_writer(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
    }

    fn wait_for_hook<T>(mut check: impl FnMut() -> Option<T>) -> T {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(result) = check() {
                return result;
            }
            assert!(Instant::now() < until, "pre-push hook did not change state");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // Run in a separate process so a real SIGINT cannot cancel any parallel test.
    #[test]
    fn git_transport_waits_for_the_pre_push_group() {
        if let Ok(mode) = std::env::var(MODE) {
            transport_child(&mode);
            return;
        }
        for mode in ["graceful", "stubborn", "timeout"] {
            let (_world, ctx) = git_fixture();
            let output = Command::new(std::env::current_exe().unwrap())
                .env_clear()
                .envs(&ctx.env.vars)
                .env(MODE, mode)
                .current_dir(ctx.root.path())
                .args([
                    "--exact",
                    "sync::git::tests::git_transport_waits_for_the_pre_push_group",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{mode}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn transport_child(mode: &str) {
        let mut env = Env::current().unwrap();
        let root = Root::resolve(&env).unwrap();
        let fifo = root.path().with_file_name("hook-fifo");
        let marker = root.path().with_file_name("hook-cleanup");
        env.vars.insert(FIFO.into(), fifo.as_os_str().into());
        env.vars.insert(CLEANUP.into(), marker.as_os_str().into());
        let fifo_name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: This is a valid C path inside the private fixture.
        assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);
        let ctx = Ctx {
            root,
            env,
            flags: Flags::default(),
        };
        let git = Git::new(&ctx, ctx.root.path());
        let remote_path = ctx.root.path().with_file_name("remote");
        let url = format!("file://{}", remote_path.display());
        git.get(["init", "--quiet", "--bare", remote_path.to_str().unwrap()])
            .unwrap();
        git.get(["remote", "add", "origin", &url]).unwrap();
        let revision = fixture_commit(&git, "candidate");
        let hook = ctx.root.path().join(".git/hooks/pre-push");
        let trap = if mode == "graceful" {
            "trap 'printf cleanup > \"$DOTS_TEST_SYNC_HOOK_CLEANUP\"; exit 0' INT"
        } else {
            "trap '' INT TERM"
        };
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\n{trap}\nexec 3<\"$DOTS_TEST_SYNC_HOOK_FIFO\"\nIFS= read -r wait <&3\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();

        let run = Run::begin(&ctx, Sink::Unreported);
        let git = Git::supervised(&run);
        let origin = Origin::load(&git, None).unwrap().unwrap();
        let interrupt = mode != "timeout";
        let controller = std::thread::spawn({
            let fifo = fifo.clone();
            move || {
                // Keep the writer alive so EOF cannot retire a stubborn hook.
                let writer = wait_for_hook(|| hook_writer(&fifo).ok());
                let attached = Instant::now();
                if interrupt {
                    // SAFETY: only this isolated child has installed the tested Run.
                    assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGINT) }, 0);
                }
                (writer, attached)
            }
        });
        let budget = Duration::from_secs(2);
        let start = Instant::now();
        if interrupt {
            assert_eq!(
                remote::push(&git, &run, &origin, None, &revision),
                Err(PushError::Unconfirmed)
            );
            assert!(run.cancelled());
        } else {
            let command = git
                .command(["push", "origin", "HEAD:refs/heads/dev"])
                .unwrap();
            assert_eq!(
                run.probe_detached(command, budget).unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
            assert!(start.elapsed() >= budget);
            assert!(!run.cancelled());
        }
        let (_writer, attached) = controller.join().unwrap();
        if mode == "graceful" {
            assert_eq!(fs::read(marker).unwrap(), b"cleanup");
        } else if mode == "stubborn" {
            assert!(attached.elapsed() >= Duration::from_millis(500));
        }
        // ENXIO means the hook closed its read end, independent of PID reuse.
        assert_eq!(
            hook_writer(&fifo).unwrap_err().raw_os_error(),
            Some(libc::ENXIO)
        );
    }
}
