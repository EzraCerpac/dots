use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{self, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tempfile::TempDir;
use toml_edit::{DocumentMut, Item, TableLike};

use crate::{process::Cwd, run::Run};

use super::guard::private_dir;

use super::git::{
    Entry, Git, Tree, checked, index_row, invalid, local, oid, records, relative, split,
};

#[derive(Debug)]
pub(super) enum ScanError {
    Missing { declared: bool },
    Failed,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct FindingLocation {
    pub line: Option<usize>,
    pub rule: Option<String>,
}

pub(super) struct Scratch<'a> {
    pub dir: TempDir,
    pub git: Git<'a>,
    pub live: Git<'a>,
}

impl<'a> Scratch<'a> {
    pub fn new(live: &Git<'a>, git_dir: &Path) -> io::Result<Self> {
        let dir = private_dir(git_dir, "dots-sync-")?;
        let git = live.indexed(&dir.path().join("snapshot.index"));
        Ok(Self {
            dir,
            git,
            live: live.clone(),
        })
    }

    pub fn nonce(&self) -> io::Result<&str> {
        self.dir
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid("invalid temporary path"))
    }

    pub fn capture(&self, base: &str) -> io::Result<String> {
        self.live.ensure_dense_index()?;
        self.git
            .get(["-c", "core.sparseCheckout=false", "read-tree", base])?;
        // Seed only exact, public paths tracked in the real index but ignored
        // in the worktree. Forcing an add by pathspec can recurse into a
        // directory that replaced an indexed file.
        let ignored = self.live.get([
            "ls-files",
            "-z",
            "--cached",
            "--stage",
            "--ignored",
            "--exclude-standard",
        ])?;
        let mut index = Vec::new();
        for entry in records(&ignored) {
            let (header, raw) = split(entry, b'\t')?;
            if local(&relative(raw)?) {
                continue;
            }
            if !header.ends_with(b" 0") {
                return Err(invalid("unmerged path in the Git index"));
            }
            index.extend_from_slice(entry);
            index.push(0);
        }
        if !index.is_empty() {
            self.git.update_index(&index)?;
        }
        let listed = self.git.get([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])?;
        let mut paths = tempfile::tempfile_in(self.dir.path())?;
        for raw in records(&listed) {
            if !local(&relative(raw)?) {
                paths.write_all(raw)?;
                paths.write_all(&[0])?;
            }
        }
        if paths.stream_position()? != 0 {
            paths.rewind()?;
            checked(self.git.output_with_stdin(
                [
                    "--literal-pathspecs",
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.sparseCheckout=false",
                    "add",
                    "-A",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ],
                Stdio::from(paths),
            )?)?;
        }
        self.live.ensure_dense_index()?;
        self.commit_changes(base)
    }

    pub fn omit(
        &self,
        base: &str,
        candidate: &str,
        rejected: &mut BTreeSet<PathBuf>,
        home: Option<&Path>,
    ) -> io::Result<String> {
        let before = self.git.tree(base)?;
        let after = self.git.tree(candidate)?;
        let mut index_info = Vec::new();
        self.omit_declarations(base, &before, &after, rejected, &mut index_info, home)?;
        for path in after.keys().filter(|path| overlaps(rejected, path)) {
            index_row(&mut index_info, path, None, base.len());
        }
        for (path, entry) in before.iter().filter(|(path, _)| overlaps(rejected, path)) {
            index_row(&mut index_info, path, Some(entry), base.len());
        }
        self.git.update_index(&index_info)?;
        self.commit_changes(base)
    }

    fn commit_changes(&self, base: &str) -> io::Result<String> {
        let tree = self.git.id(["write-tree"])?;
        if tree == self.git.id(["rev-parse", &format!("{base}^{{tree}}")])? {
            Ok(base.into())
        } else {
            self.git
                .commit(&tree, &[base], "Save local configuration edits")
        }
    }

    fn omit_declarations(
        &self,
        base: &str,
        before: &Tree,
        after: &Tree,
        rejected: &mut BTreeSet<PathBuf>,
        index: &mut Vec<u8>,
        home: Option<&Path>,
    ) -> io::Result<()> {
        let staged = self.live.get([
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            "-z",
            base,
            "--",
        ])?;
        for (path, entry) in after {
            let old = before.get(path);
            if !super::validation::is_mise_config(path)
                || overlaps(rejected, path)
                || Some(entry) == old
                || !matches!(entry.mode.as_str(), "100644" | "100755")
            {
                continue;
            }
            let mut doc = self.config_blob(entry)?;
            let old = old
                .map(|entry| self.config_blob(entry))
                .transpose()?
                .unwrap_or_default();
            let old = old.get("dotfiles").and_then(Item::as_table_like);
            let Some(declarations) = doc.get_mut("dotfiles").and_then(Item::as_table_like_mut)
            else {
                continue;
            };
            let omit: Vec<_> = declarations
                .iter()
                .filter(|(target, item)| {
                    old.and_then(|table| table.get(target))
                        .is_none_or(|previous| previous.to_string() != item.to_string())
                })
                .filter(|(_, item)| names_source(item, self.live.root(), home, rejected))
                .map(|(target, _)| target.to_owned())
                .collect();
            if omit.is_empty() {
                continue;
            }
            // Keep an intentionally staged version whole in the real index.
            if records(&staged).any(|raw| raw == path.as_os_str().as_bytes()) {
                rejected.insert(path.clone());
                continue;
            }
            for target in omit {
                if let Some(previous) = old.and_then(|table| table.get(&target)) {
                    declarations.insert(&target, previous.clone());
                } else {
                    declarations.remove(&target);
                }
            }
            if declarations.is_empty() && old.is_none() {
                doc.remove("dotfiles");
            }
            let mut blob = tempfile::tempfile_in(self.dir.path())?;
            write!(blob, "{doc}")?;
            blob.rewind()?;
            let output = self
                .git
                .output_with_stdin(["hash-object", "-w", "--stdin"], Stdio::from(blob))?;
            let entry = Entry {
                mode: entry.mode.clone(),
                oid: oid(checked(output)?.trim_ascii())?,
            };
            index_row(index, path, Some(&entry), base.len());
        }
        Ok(())
    }

    fn config_blob(&self, entry: &Entry) -> io::Result<DocumentMut> {
        let bytes = self.git.get(["cat-file", "blob", &entry.oid])?;
        std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| invalid("could not read adopted declaration"))
    }

    pub fn scan(
        &self,
        run: &Run<'_>,
        include: &str,
        excludes: &[&str],
    ) -> Result<BTreeMap<PathBuf, FindingLocation>, ScanError> {
        let include = oid(include.as_bytes()).map_err(|_| ScanError::Failed)?;
        let mut revs = format!(
            "--root --full-history --diff-merges=first-parent --no-ext-diff --no-textconv --no-renames --text {include}^{{commit}}"
        );
        for excluded in excludes {
            let excluded = oid(excluded.as_bytes()).map_err(|_| ScanError::Failed)?;
            write!(&mut revs, " ^{excluded}^{{commit}}").map_err(|_| ScanError::Failed)?;
        }
        revs.push_str(" --");
        let scanner = run.tool("gitleaks");
        if scanner.is_symlink()
            && scanner.canonicalize().ok().is_some_and(|target| {
                crate::process::mise_binary(&run.ctx().env)
                    .ok()
                    .and_then(|mise| mise.canonicalize().ok())
                    == Some(target)
            })
        {
            return Err(missing_scanner(run));
        }
        // Excluding the included commit itself leaves nothing to scan, but sync
        // still requires gitleaks. Any other range is scanned, even one that
        // may turn out empty.
        if excludes.contains(&include.as_str()) {
            return if scanner.is_absolute() && crate::process::is_executable(&scanner) {
                Ok(BTreeMap::new())
            } else {
                Err(missing_scanner(run))
            };
        }
        let mut cmd = run
            .ctx()
            .command(scanner, Cwd::Root)
            .map_err(|_| ScanError::Failed)?;
        let git_environment = self
            .live
            .command(["version"])
            .map_err(|_| ScanError::Failed)?;
        for (name, value) in git_environment.get_envs() {
            if name.as_bytes().starts_with(b"GIT_") {
                match value {
                    Some(value) => {
                        cmd.env(name, value);
                    }
                    None => {
                        cmd.env_remove(name);
                    }
                }
            }
        }
        let report = self.dir.path().join("gitleaks.json");
        if report.exists() {
            fs::remove_file(&report).map_err(|_| ScanError::Failed)?;
        }
        cmd.args([
            "git",
            "--no-banner",
            "--no-color",
            "--log-level=error",
            "--redact=100",
            "--report-format=json",
            "--exit-code=97",
        ])
        .arg(format!("--log-opts={revs}"))
        .arg("--report-path")
        .arg(&report)
        .env("GIT_GRAFT_FILE", self.dir.path().join("no-grafts"));
        // Match the native scanner: explicitly select the live policy files
        // when present, and otherwise let gitleaks select its defaults.
        let config = self.live.root().join(".gitleaks.toml");
        let mut policy = RuleNames::Unknown;
        if config.exists() {
            cmd.arg("--config").arg(&config);
            if let Ok(text) = fs::read_to_string(config)
                && let Ok(document) = text.parse()
            {
                policy = RuleNames::Project(document);
            }
        } else if ["GITLEAKS_CONFIG", "GITLEAKS_CONFIG_TOML"]
            .iter()
            .all(|name| run.ctx().env.get(name).is_none())
        {
            policy = RuleNames::Default;
        }
        let ignore = self.live.root().join(".gitleaksignore");
        if ignore.exists() {
            cmd.arg("--gitleaks-ignore-path").arg(ignore);
        }
        cmd.arg(self.live.root()).stdin(Stdio::null());
        let output = run
            .probe_detached(cmd, Duration::from_secs(60))
            .map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    missing_scanner(run)
                } else {
                    ScanError::Failed
                }
            })?;
        if !matches!(output.status.code(), Some(0 | 97)) || !output.stderr.is_empty() {
            return Err(ScanError::Failed);
        }
        let findings = read_findings(File::open(&report).map_err(|_| ScanError::Failed)?, &policy)?;
        if output.status.success() != findings.is_empty() {
            return Err(ScanError::Failed);
        }
        Ok(findings)
    }
}

fn names_source(
    item: &Item,
    root: &Path,
    home: Option<&Path>,
    rejected: &BTreeSet<PathBuf>,
) -> bool {
    let matches = |source: &str| {
        let path = source
            .strip_prefix("~/")
            .and_then(|path| home.map(|home| home.join(path)))
            .unwrap_or_else(|| root.join(source));
        path.strip_prefix(root)
            .is_ok_and(|relative| rejected.contains(relative))
    };
    let record = |table: &dyn TableLike| {
        table
            .get("source")
            .and_then(Item::as_str)
            .is_some_and(matches)
    };
    let Some(table) = item.as_table_like() else {
        return item.as_str().is_some_and(matches);
    };
    if record(table) {
        return true;
    }
    let Some(variants) = table.get("variants") else {
        return false;
    };
    variants.as_array().is_some_and(|variants| {
        variants
            .iter()
            .filter_map(toml_edit::Value::as_inline_table)
            .any(|item| record(item))
    }) || variants
        .as_array_of_tables()
        .is_some_and(|variants| variants.iter().any(|item| record(item)))
}

fn missing_scanner(run: &Run<'_>) -> ScanError {
    let declared = crate::process::Mise::new(run.ctx())
        .and_then(|mise| mise.command_active(["tool", "--json", "gitleaks"]))
        .ok()
        .and_then(|mut cmd| {
            cmd.env("MISE_NO_HOOKS", "1")
                .env("MISE_NO_ENV", "1")
                .env("MISE_OFFLINE", "1")
                .env("MISE_SAFE", "1");
            run.probe_detached(cmd, Duration::from_secs(3)).ok()
        })
        .filter(|output| output.status.success())
        .and_then(|output| serde_json::from_slice::<serde_json::Value>(&output.stdout).ok())
        .is_some_and(|tool| tool["config_source"].is_object());
    ScanError::Missing { declared }
}

enum RuleNames {
    Unknown,
    Default,
    Project(toml_edit::DocumentMut),
}

impl RuleNames {
    fn permits(&self, rule: &str) -> bool {
        if rule.len() > 64
            || !rule.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            || !rule.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
            })
        {
            return false;
        }
        // These are documented IDs in the built-in config. An unknown
        // detector name supplies no receipt text.
        let built_in = matches!(
            rule,
            "github-pat" | "github-fine-grained-pat" | "generic-api-key" | "private-key"
        );
        match self {
            Self::Unknown => false,
            Self::Default => built_in,
            Self::Project(doc) => {
                if doc
                    .get("rules")
                    .and_then(toml_edit::Item::as_array_of_tables)
                    .is_some_and(|rules| {
                        rules.iter().any(|table| {
                            table.get("id").and_then(toml_edit::Item::as_str) == Some(rule)
                        })
                    })
                {
                    return true;
                }
                let Some(extend) = doc.get("extend") else {
                    return false;
                };
                built_in
                    && extend.get("useDefault").and_then(toml_edit::Item::as_bool) == Some(true)
                    && !extend
                        .get("disabledRules")
                        .and_then(toml_edit::Item::as_array)
                        .is_some_and(|disabled| disabled.iter().any(|id| id.as_str() == Some(rule)))
            }
        }
    }
}

fn read_findings(
    report: impl std::io::Read,
    rules: &RuleNames,
) -> Result<BTreeMap<PathBuf, FindingLocation>, ScanError> {
    #[derive(Deserialize)]
    struct Finding {
        #[serde(rename = "File")]
        file: String,
        #[serde(rename = "StartLine")]
        line: Option<serde_json::Value>,
        #[serde(rename = "RuleID")]
        rule: Option<serde_json::Value>,
    }
    let findings = serde_json::from_reader::<_, Option<Vec<Finding>>>(io::BufReader::new(report))
        .map_err(|_| ScanError::Failed)?
        .unwrap_or_default();
    let mut paths = BTreeMap::new();
    for finding in findings {
        let path = relative(finding.file.as_bytes()).map_err(|_| ScanError::Failed)?;
        if path
            .components()
            .collect::<PathBuf>()
            .as_os_str()
            .as_bytes()
            != finding.file.as_bytes()
        {
            return Err(ScanError::Failed);
        }
        let line = finding
            .line
            .as_ref()
            .and_then(serde_json::Value::as_u64)
            .and_then(|line| usize::try_from(line).ok())
            .filter(|&line| line > 0);
        let rule = finding
            .rule
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .filter(|rule| rules.permits(rule))
            .map(str::to_owned);
        paths.entry(path).or_insert(FindingLocation { line, rule });
    }
    Ok(paths)
}

pub(super) fn overlaps(paths: &BTreeSet<PathBuf>, path: &Path) -> bool {
    use std::ops::Bound::{Excluded, Unbounded};
    path.ancestors().any(|parent| paths.contains(parent))
        || paths
            .range::<Path, _>((Excluded(path), Unbounded))
            .next()
            .is_some_and(|other| other.starts_with(path))
}

pub(super) fn changed(before: &Tree, after: &Tree) -> Vec<PathBuf> {
    if std::ptr::eq(before, after) || before == after {
        return Vec::new();
    }
    let mut paths: Vec<_> = before
        .iter()
        .filter_map(|(path, entry)| (after.get(path) != Some(entry)).then_some(path))
        .chain(after.keys().filter(|path| !before.contains_key(*path)))
        .cloned()
        .collect();
    paths.sort_unstable();
    paths
}

pub(super) fn machine_local_in_history(
    git: &Git<'_>,
    revision: &str,
    published: &[&str],
) -> io::Result<bool> {
    let mut args = vec!["rev-list", revision, "--not"];
    args.extend_from_slice(published);
    let commits = git.text(args)?;
    let mut trees = HashSet::new();
    for commit in commits.lines() {
        let touched = git.get([
            "diff-tree",
            "--root",
            "-m",
            "-r",
            "--no-commit-id",
            "--no-renames",
            "--name-only",
            "-z",
            commit,
        ])?;
        for path in records(&touched) {
            if local(&relative(path)?) {
                return Ok(true);
            }
        }
        let tree = git.id(["rev-parse", &format!("{commit}^{{tree}}")])?;
        if trees.insert(tree.clone()) && git.tree(&tree)?.keys().any(|path| local(path)) {
            return Ok(true);
        }
    }
    Ok(false)
}

use std::fmt::Write as _;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        run::Sink,
        sync::tests::{fixture_commit, git_fixture},
    };
    use std::os::unix::fs::PermissionsExt;

    fn scratch<'a>(git: &Git<'a>) -> Scratch<'a> {
        let git_dir = git.root().join(".git");
        Scratch::new(git, &git_dir).unwrap()
    }

    #[test]
    fn rejects_a_scanner_error_even_with_success_status_and_empty_json() {
        let (fixture, mut ctx) = git_fixture();
        let bin = fixture.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let scanner = bin.join("gitleaks");
        fs::write(&scanner, b"#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = --report-path ]; then shift; printf '[]' > \"$1\"; fi\n  shift\ndone\nprintf 'internal scanner error\\n' >&2\nexit 0\n").unwrap();
        fs::set_permissions(&scanner, fs::Permissions::from_mode(0o700)).unwrap();
        let path = ctx.env.get("PATH").unwrap();
        let path =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(path))).unwrap();
        ctx.env.vars.insert("PATH".into(), path);

        let git = Git::new(&ctx, ctx.root.path());
        let revision = fixture_commit(&git, "seed");
        let scratch = scratch(&git);
        let run = Run::begin(&ctx, Sink::Unreported);
        assert!(matches!(
            scratch.scan(&run, &revision, &[]),
            Err(ScanError::Failed)
        ));

        // Only a range that excludes its own full commit ID skips the scanner.
        let child = git
            .commit(&format!("{revision}^{{tree}}"), &[&revision], "child")
            .unwrap();
        assert!(scratch.scan(&run, &child, &[&child]).unwrap().is_empty());
        assert!(
            scratch
                .scan(&run, &child, &[&revision, &child])
                .unwrap()
                .is_empty()
        );
        for (include, excludes) in [
            (&child, vec![revision.as_str()]),
            (&revision, vec![child.as_str()]),
            (&child, vec![child.as_str(), "dev"]),
            (&child, vec![&child[..12]]),
        ] {
            assert!(matches!(
                scratch.scan(&run, include, &excludes),
                Err(ScanError::Failed)
            ));
        }
    }

    #[test]
    fn finding_metadata_discards_unverified_rule_names_and_invalid_lines() {
        let json = br#"[
            {"File":"nested/token","RuleID":"github-pat","StartLine":2,"Secret":"unused secret text"},
            {"File":"forged","RuleID":"not-a-built-in-rule","StartLine":"31337"},
            {"File":"control","RuleID":"github-pat\nforged diagnostic","StartLine":0},
            {"File":"negative","RuleID":42,"StartLine":-1},
            {"File":"missing"}
        ]"#;
        let found = read_findings(&json[..], &RuleNames::Default).unwrap();
        assert_eq!(
            found[Path::new("nested/token")],
            FindingLocation {
                rule: Some("github-pat".into()),
                line: Some(2)
            },
        );
        for path in ["forged", "control", "negative", "missing"] {
            assert_eq!(found[Path::new(path)], FindingLocation::default());
        }
        for path in [
            "../outside",
            "/absolute",
            "nested/./token",
            "nested//token",
            ".git/index",
        ] {
            let report = serde_json::to_vec(&[serde_json::json!({ "File": path })]).unwrap();
            assert!(matches!(
                read_findings(&report[..], &RuleNames::Default),
                Err(ScanError::Failed)
            ));
        }
        assert!(matches!(
            read_findings(
                &br#"[{"RuleID":"github-pat","StartLine":2}]"#[..],
                &RuleNames::Default
            ),
            Err(ScanError::Failed)
        ));
    }

    #[test]
    fn native_scan_reports_a_verified_default_rule_and_positive_line() {
        let (_fixture, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        let base = fixture_commit(&git, "seed");
        fs::create_dir(git.root().join("nested")).unwrap();
        let fixture_token = ["ghp_", "Ab3De6Gh9Jk2Mn5Pq8St1Uv4Wx7Yz0Bc3Ef6"].concat();
        fs::write(
            git.root().join("nested/token"),
            format!("header\n{fixture_token}\n"),
        )
        .unwrap();
        git.get(["add", "nested/token"]).unwrap();
        let revision = fixture_commit(&git, "token fixture");
        let scratch = scratch(&git);
        let run = Run::begin(&ctx, Sink::Unreported);
        let found = scratch.scan(&run, &revision, &[&base]).unwrap();
        assert_eq!(
            found[Path::new("nested/token")],
            FindingLocation {
                rule: Some("github-pat".into()),
                line: Some(2)
            },
        );
    }

    #[test]
    fn native_scan_checks_intermediate_and_merge_resolutions_with_live_policy() {
        let (_fixture, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        let base = fixture_commit(&git, "seed");
        git.get(["checkout", "-qb", "side"]).unwrap();
        let side_path = "Side marker.txt";
        let merge_path = "Merge marker.txt";
        let marker = b"dots-fixture-marker\n";
        fs::write(git.root().join(side_path), marker).unwrap();
        git.get(["add", "--", side_path]).unwrap();
        let added = fixture_commit(&git, "add fixture marker");
        git.get(["rm", "--", side_path]).unwrap();
        let side = fixture_commit(&git, "remove fixture marker");

        git.get(["checkout", "-q", "dev"]).unwrap();
        let lower_case_path = "side marker.txt";
        fs::write(git.root().join(lower_case_path), marker).unwrap();
        git.get(["add", "--", lower_case_path]).unwrap();
        let first = fixture_commit(&git, "nonmatching case");
        fs::write(git.root().join(merge_path), marker).unwrap();
        git.get(["add", "--", merge_path]).unwrap();
        let tree = git.id(["write-tree"]).unwrap();
        let merged = git
            .id([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit-tree",
                &tree,
                "-p",
                &first,
                "-p",
                &side,
                "-m",
                "merge resolution",
            ])
            .unwrap();

        fs::write(
            git.root().join(".gitleaks.toml"),
            r"[[rules]]
id = 'fixture-marker'
description = 'Fixture marker'
regex = 'dots-fixture-marker'
path = '^(Side|Merge) marker\.txt$'
",
        )
        .unwrap();
        let scratch = scratch(&git);
        let run = Run::begin(&ctx, Sink::Unreported);
        let found = match scratch.scan(&run, &merged, &[&base]) {
            Err(ScanError::Missing { .. }) => return,
            result => result.unwrap(),
        };
        assert_eq!(
            found.keys().cloned().collect::<BTreeSet<_>>(),
            BTreeSet::from([side_path.into(), merge_path.into()])
        );
        for path in [side_path, merge_path] {
            assert_eq!(
                found[Path::new(path)],
                FindingLocation {
                    rule: Some("fixture-marker".into()),
                    line: Some(1)
                }
            );
        }
        assert_eq!(
            scratch
                .scan(&run, &merged, &[&side])
                .unwrap()
                .into_keys()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([merge_path.into()])
        );

        fs::write(
            git.root().join(".gitleaksignore"),
            format!("{added}:{side_path}:fixture-marker:1\n"),
        )
        .unwrap();
        assert_eq!(
            scratch
                .scan(&run, &merged, &[&base])
                .unwrap()
                .into_keys()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([merge_path.into()])
        );
    }

    #[test]
    fn cutover_snapshot_cancellation_reaps_git_and_preserves_pathspec_stdin() {
        use std::time::Instant;

        const CHILD: &str = "DOTS_TEST_SNAPSHOT_CANCEL_CHILD";
        let (fixture, mut ctx) = git_fixture();
        if std::env::var_os(CHILD).is_none() {
            // Deliver a real signal only to the isolated test process.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .env_clear()
                .envs(&ctx.env.vars)
                .env(CHILD, "1")
                .current_dir(ctx.root.path())
                .args([
                    "--exact",
                    "sync::snapshot::tests::cutover_snapshot_cancellation_reaps_git_and_preserves_pathspec_stdin",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let git = Git::new(&ctx, ctx.root.path());
        git.get(["config", "user.name", "Fixture"]).unwrap();
        git.get(["config", "user.email", "fixture@example.invalid"])
            .unwrap();
        let before = fixture_commit(&git, "base");
        let path = "literal[1] path";
        fs::write(git.root().join(path), b"private fixture").unwrap();
        let candidate = scratch(&git).capture(&before).unwrap();
        assert!(git.tree(&candidate).unwrap().contains_key(Path::new(path)));

        let world = fixture.path().canonicalize().unwrap();
        let ready = world.join("ready");
        let paths = world.join("pathspec");
        let expired = world.join("expired");
        let bin = world.join("bin");
        fs::create_dir(&bin).unwrap();
        let search = ctx.env.get("PATH").unwrap();
        let real = std::env::split_paths(search)
            .map(|dir| dir.join("git"))
            .find(|path| path.is_absolute() && path.is_file())
            .unwrap();
        let shim = bin.join("git");
        fs::write(
            &shim,
            br#"#!/bin/sh
set -eu
for arg in "$@"; do
    if [ "$arg" = --pathspec-from-file=- ]; then
        trap 'exit 130' INT TERM
        cat > "$DOTS_TEST_SNAPSHOT_WORLD/pathspec"
        : > "$DOTS_TEST_SNAPSHOT_WORLD/ready"
        sleep 4
        : > "$DOTS_TEST_SNAPSHOT_WORLD/expired"
        exit 0
    fi
done
exec "$DOTS_TEST_SNAPSHOT_GIT" "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
        let search =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(search)))
                .unwrap();
        ctx.env.vars.extend([
            ("PATH".into(), search),
            ("DOTS_TEST_SNAPSHOT_WORLD".into(), world.into_os_string()),
            ("DOTS_TEST_SNAPSHOT_GIT".into(), real.into_os_string()),
        ]);
        let run = Run::begin(&ctx, Sink::Unreported);
        let controller = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !ready.exists() {
                assert!(Instant::now() < deadline, "snapshot did not read its stdin");
                std::thread::sleep(Duration::from_millis(10));
            }
            use nix::libc;
            // SAFETY: This test runs in its own process with a live Run.
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGINT) }, 0);
        });
        assert!(scratch(&Git::supervised(&run)).capture(&before).is_err());
        controller.join().unwrap();
        assert!(run.cancelled());
        assert!(records(&fs::read(paths).unwrap()).any(|row| row == path.as_bytes()));
        assert!(!expired.exists(), "Git completed its blocking fallback");
        let _ = run.end(0);
    }

    #[test]
    fn snapshot_omits_root_private_aliases_and_preserves_the_real_index() {
        let (_fixture, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        git.get(["config", "user.name", "Fixture"]).unwrap();
        git.get(["config", "user.email", "fixture@example.invalid"])
            .unwrap();
        let before = fixture_commit(&git, "seed");
        let private_paths = [
            "ConFiG.Local.TOML",
            "Config.Host-Fixture.Toml",
            "MiSeRc.toml",
            "MiSe.Fixture.LoCk",
            "MiSe.LoCk",
            "LOCKS/fixture",
            ".Setup-State/fixture",
            "conf.d/00-dots-manager.toml",
        ];
        for path in private_paths {
            let file = git.root().join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"machine-local fixture").unwrap();
        }
        let public = "public/Config.Local.TOML";
        fs::create_dir(git.root().join("public")).unwrap();
        fs::write(git.root().join(public), b"public fixture").unwrap();
        let index_path = git.root().join(".git/index");
        let original_index = fs::read(&index_path).unwrap();
        let scratch = scratch(&git);
        let candidate = scratch.capture(&before).unwrap();

        assert_eq!(
            changed(
                &git.tree(&before).unwrap(),
                &scratch.git.tree(&candidate).unwrap()
            ),
            [PathBuf::from(public)]
        );
        assert_eq!(fs::read(index_path).unwrap(), original_index);
        assert_eq!(git.id(["rev-parse", "HEAD"]).unwrap(), before);
        for path in private_paths {
            assert_eq!(
                fs::read(git.root().join(path)).unwrap(),
                b"machine-local fixture"
            );
        }
    }

    #[test]
    fn cr13_snapshot_includes_an_ignored_public_file_tracked_in_the_real_index() {
        let (_world, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        git.get(["config", "user.name", "Fixture"]).unwrap();
        git.get(["config", "user.email", "fixture@example.invalid"])
            .unwrap();
        let root = git.root();
        fs::write(root.join(".gitignore"), "/forced\n/config.local.toml\n").unwrap();
        git.get(["add", ".gitignore"]).unwrap();
        let before = fixture_commit(&git, "ignore fixture paths");
        fs::write(root.join("forced"), b"intentionally staged\n").unwrap();
        fs::write(root.join("config.local.toml"), b"local fixture\n").unwrap();
        fs::write(root.join("ordinary"), b"ordinary independent edit\n").unwrap();
        git.get(["add", "-f", "forced", "config.local.toml"])
            .unwrap();
        let index_path = root.join(".git/index");
        let index = fs::read(&index_path).unwrap();
        let scratch = Scratch::new(&git, &root.join(".git")).unwrap();
        let candidate = scratch.capture(&before).unwrap();
        let tree = git.tree(&candidate).unwrap();
        assert!(tree.contains_key(Path::new("ordinary")));
        assert!(!tree.contains_key(Path::new("config.local.toml")));
        assert_eq!(fs::read(index_path).unwrap(), index);
        assert_eq!(
            git.get(["show", &format!("{candidate}:forced")]).unwrap(),
            b"intentionally staged\n"
        );
    }

    #[test]
    fn cr13_snapshot_keeps_untracked_ignored_descendants_out_of_replaced_files() {
        let (_world, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        git.get(["config", "user.name", "Fixture"]).unwrap();
        git.get(["config", "user.email", "fixture@example.invalid"])
            .unwrap();
        let root = git.root();
        fs::write(
            root.join(".gitignore"),
            "/replaced/ignored-*\n/only-ignored/*\n",
        )
        .unwrap();
        for file in ["replaced", "only-ignored"] {
            fs::write(root.join(file), b"tracked file\n").unwrap();
        }
        git.get(["add", ".gitignore", "replaced", "only-ignored"])
            .unwrap();
        let before = fixture_commit(&git, "tracked files before directory replacements");

        for file in ["replaced", "only-ignored"] {
            fs::remove_file(root.join(file)).unwrap();
            fs::create_dir(root.join(file)).unwrap();
        }
        for path in [
            "replaced/public",
            "replaced/ignored-tracked",
            "replaced/ignored-untracked",
            "only-ignored/untracked",
        ] {
            fs::write(root.join(path), format!("{path}\n")).unwrap();
        }
        git.get(["add", "-f", "replaced/ignored-tracked"]).unwrap();
        let index_path = root.join(".git/index");
        let index = fs::read(&index_path).unwrap();
        let candidate = scratch(&git).capture(&before).unwrap();
        let tree = git.tree(&candidate).unwrap();
        assert_eq!(fs::read(index_path).unwrap(), index);
        for path in ["replaced/public", "replaced/ignored-tracked"] {
            assert_eq!(
                git.get(["show", &format!("{candidate}:{path}")]).unwrap(),
                format!("{path}\n").as_bytes()
            );
        }
        for path in [
            "replaced",
            "only-ignored",
            "replaced/ignored-untracked",
            "only-ignored/untracked",
        ] {
            assert!(
                !tree.contains_key(Path::new(path)),
                "unexpected candidate path {path}"
            );
        }
    }

    #[test]
    fn unpublished_private_history_blocks_even_when_the_latest_tree_removes_it() {
        let (_fixture, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        let before = fixture_commit(&git, "seed");
        for path in ["MiSe.Fixture.LoCk", "CoNfIg.LoCaL.TOML"] {
            fs::write(git.root().join(path), b"machine-local fixture").unwrap();
            git.get(["add", path]).unwrap();
            let tracked = fixture_commit(&git, "accidentally tracked");
            git.get(["rm", "--", path]).unwrap();
            let latest = fixture_commit(&git, "removed again");
            assert!(machine_local_in_history(&git, &latest, &[&before]).unwrap());
            assert!(machine_local_in_history(&git, &latest, &[&tracked]).unwrap());
            assert!(!machine_local_in_history(&git, &latest, &[&latest]).unwrap());
        }
    }

    #[test]
    fn snapshot_refuses_configured_sparse_checkout_or_a_skip_worktree_absence() {
        let (_fixture, ctx) = git_fixture();
        let git = Git::new(&ctx, ctx.root.path());
        let path = "tracked.txt";
        fs::write(git.root().join(path), b"tracked fixture").unwrap();
        git.get(["add", path]).unwrap();
        let before = fixture_commit(&git, "seed");
        let scratch = scratch(&git);
        let index_path = git.root().join(".git/index");

        git.get(["config", "core.sparseCheckout", "true"]).unwrap();
        assert!(scratch.capture(&before).is_err());
        git.get(["config", "core.sparseCheckout", "false"]).unwrap();
        assert_eq!(scratch.capture(&before).unwrap(), before);

        git.get(["update-index", "--skip-worktree", "--", path])
            .unwrap();
        fs::remove_file(git.root().join(path)).unwrap();
        let index = fs::read(&index_path).unwrap();
        assert!(scratch.capture(&before).is_err());
        assert_eq!(fs::read(index_path).unwrap(), index);
        assert!(!git.root().join(path).exists());
        assert_eq!(git.id(["rev-parse", "HEAD"]).unwrap(), before);
    }
}
