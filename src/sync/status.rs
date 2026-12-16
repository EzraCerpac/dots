//! Observe local Git state without starting sync, recovery or a branch switch.
use super::*;

#[derive(Default)]
pub(crate) struct Source {
    pub origin: Option<String>,
    pub branch: String,
    pub edits: Vec<PathBuf>,
    pub uncertain: bool,
    pub ahead: Option<u64>,
    pub issue: Option<run::Issue>,
}

impl Source {
    pub(crate) fn unpushed_summary(&self) -> String {
        match self.ahead {
            Some(count) => {
                let unit = if count == 1 { "commit" } else { "commits" };
                format!("{count} unpushed {unit} vs cached origin/dev")
            }
            None => "no cached origin/dev; unpushed count unknown".into(),
        }
    }
}

pub(crate) fn inspect(run: &Run<'_>, expected: Option<RepoSetting>) -> Source {
    inspect_git(&Git::supervised(run), expected)
}

pub(crate) fn preview(ctx: &Ctx, expected: Option<RepoSetting>) -> Source {
    inspect_git(&Git::new(ctx, ctx.root.path()), expected)
}

fn inspect_git(git: &Git<'_>, expected: Option<RepoSetting>) -> Source {
    let mut source = Source::default();
    if let Err(Note(reason, action)) = read(git, expected, &mut source) {
        source.issue = Some(run::Issue::new(reason, action));
    }
    source
}

fn read(git: &Git<'_>, expected: Option<RepoSetting>, source: &mut Source) -> Result<(), Note> {
    let check = "Check the configuration checkout with git status, then rerun dots status.";
    if git
        .root()
        .join(".git")
        .symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        return if expected.is_none() {
            Ok(())
        } else {
            Err(Note::new(
                "the configured source remote is missing",
                "Check dots_source_repo and git remote, then rerun dots status.",
            ))
        };
    }
    let (dir, common) = repository_dirs(git).or_note(NOT_GIT, check)?;
    let checkout = shape(git).or_note(NOT_GIT, check)?;
    source.branch = checkout
        .head
        .as_deref()
        .map(|name| name.to_string_lossy().replacen("refs/heads/", "", 1))
        .unwrap_or_else(|| "detached HEAD".into());
    (source.edits, source.uncertain) = working_edits(git, source.branch == "dev")
        .or_note("Could not check for uncommitted edits", check)?;
    source.origin = checked_origin(git, expected)
        .map_err(|Note(reason, _)| {
            Note(
                reason,
                "Check origin and dots_source_repo, then rerun dots status.",
            )
        })?
        .map(|origin| origin.fetch);
    if let Some(problem) = protected_shape_problem(&checkout) {
        return Err(problem);
    }
    if checkout::has_pending(&dir) || dotfiles::has_pending(&dir) {
        return Err(Note::new(
            "Sync recovery pending",
            "Review the previous sync with dots sync --last.",
        ));
    }
    check_branch(&checkout, source.origin.is_some())?;
    if source.origin.is_none() {
        return Ok(());
    }
    check_metadata(git, &dir, &common)?;
    let mut query = |args: &[&str]| {
        git.output(args)
            .or_note("Could not inspect source refs", check)
    };
    let failure = |reason| Note::new(reason, check);
    if can_select_dev(&checkout) {
        if (!source.edits.is_empty() && !source.uncertain)
            || source::dev_plan(&mut query, &failure)?.is_none()
        {
            return Err(Note::new(
                "Sync cannot switch main to dev",
                "Review local edits and branches. Sync needs clean main matching origin/main and no divergent local dev.",
            ));
        }
        let trees = git
            .get(["worktree", "list", "--porcelain", "-z"])
            .or_note("Could not inspect Git worktrees", check)?;
        if git::records(&trees).any(|line| line == b"branch refs/heads/dev") {
            return Err(Note::new(
                "Another checkout holds dev",
                "Use the dev checkout in another worktree or switch it off dev first.",
            ));
        }
        if source.uncertain {
            return Err(Note::new(
                "Cannot confirm a clean main without Git filters",
                check,
            ));
        }
        // A nested checkout can have its own filters. Detect gitlinks without
        // entering submodules or claiming their working trees are clean.
        let index = git
            .get([
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "--stage",
                "-z",
            ])
            .or_note("Could not check the index for submodules", check)?;
        if git::records(&index).any(|entry| entry.starts_with(b"160000 ")) {
            return Err(Note::new(
                "Cannot confirm a clean main without checking submodules",
                "Check git status in the configuration directory before switching to dev.",
            ));
        }
    }
    if common != checkout.common_dir || dir.join("index.lock").exists() {
        return Err(Note::new("Git directory changed or index locked", check));
    }
    if RepoLock::is_held(&common).or_note("Could not inspect the sync lock", check)? {
        return Err(Note::new(
            "Another sync is running",
            "Wait for it to finish, then rerun dots status.",
        ));
    }
    dense_index(git)?;
    if source.branch == "dev"
        && let Some(base) = source::reference(&mut query, "refs/remotes/origin/dev", &failure)?
    {
        source.ahead = Some(
            git.text(["rev-list", "--count", &format!("{base}..HEAD")])
                .ok()
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| failure("Could not compare HEAD with cached origin/dev"))?,
        );
    }
    Ok(())
}

/// Inspect the working tree without staging a snapshot. Even
/// 'status' normally refreshes the index and can run external clean filters.
fn working_edits(git: &Git<'_>, dev: bool) -> io::Result<(Vec<PathBuf>, bool)> {
    let filters = git.output([
        "config",
        "-z",
        "--name-only",
        "--get-regexp",
        r"^filter\..*\.(clean|process|required)$",
    ])?;
    let mut command = git.command(["--no-optional-locks", "-c", "core.fsmonitor=false"])?;
    let filtered = filters.status.code() != Some(1);
    if filtered {
        for name in git::records(&git::checked(filters)?) {
            use std::os::unix::ffi::OsStrExt;
            let mut key = OsStr::from_bytes(name).to_owned();
            key.push(if name.ends_with(b".required") {
                "=false"
            } else {
                "="
            });
            command.arg("-c").arg(key);
        }
    }
    command.env("GIT_ALLOW_PROTOCOL", "").args([
        "status",
        "--porcelain=v1",
        "-z",
        "--no-renames",
        "--untracked-files=all",
        "--ignore-submodules=all",
    ]);
    let status = git::checked(git.output_command(command)?)?;
    let mut edits = Vec::new();
    let mut uncertain = filtered;
    for row in git::records(&status) {
        let path = git::relative(
            row.get(3..)
                .ok_or_else(|| git::invalid("invalid Git status"))?,
        )?;
        // Switching from main needs a clean checkout, even for machine-local files.
        if dev && git::local(&path) {
            continue;
        }
        uncertain &= row.starts_with(b" M ");
        edits.push(path);
    }
    // Only unstaged modifications can be artifacts of skipping clean filters.
    // A single unfiltered edit is sufficient to establish a dirty checkout.
    uncertain &= !edits.is_empty();
    if uncertain {
        for paths in edits.chunks(32) {
            let mut attrs = git.command([
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "check-attr",
                "-z",
                "filter",
                "--",
            ])?;
            attrs.env("GIT_ALLOW_PROTOCOL", "").args(paths);
            let values = git::checked(git.output_command(attrs)?)?;
            if git::records(&values)
                .skip(2)
                .step_by(3)
                .any(|value| matches!(value, b"unspecified" | b"unset"))
            {
                uncertain = false;
                break;
            }
        }
    }
    Ok((edits, uncertain))
}
