use std::collections::BTreeMap;
use std::path::Path;
use std::thread;

use serde::Deserialize;

use crate::config::{Exceptions, RepoSetting, Vars, selection};
use crate::config_commands;
use crate::process::{Mise, mise_version};
use crate::report::{self, Command};
use crate::run::{Issue, Outcome, Run, Sink, StageId};
use crate::{Ctx, Fail, skill};

use super::{packages, read_json, startup_error};

mod programs;

pub fn status(mut ctx: Ctx) -> Result<u8, Fail> {
    for (name, value) in [
        ("MISE_OFFLINE", "1"),
        ("MISE_SELF_UPDATE_AUTO", "0"),
        ("HOMEBREW_NO_AUTO_UPDATE", "1"),
        ("GIT_ALLOW_PROTOCOL", ""),
    ] {
        ctx.env.vars.insert(name.into(), value.into());
    }
    let ctx = &ctx;
    let run = Run::begin(ctx, Sink::Report(Command::Status)).with_rerun("dots status");
    let programs = run.start("Programs");
    let version_check = mise_version(&run).map(programs::first_line);
    let mise_line = version_check.as_ref().ok().and_then(Option::as_deref);
    let show_programs = |version: Option<&str>| {
        programs::show(&run, mise_line);
        if let Some(version) = version {
            println!("{}", one_line(version));
            links(ctx, true).show(&run, programs);
        }
        run.finish(programs, Outcome::Completed);
    };

    if !ctx.root.path().join("config.toml").is_file() {
        show_programs(None);
        let diagnostic = format!(
            "no configuration at {} (config.toml missing)",
            ctx.root.path().display()
        );
        return Ok(startup_error(
            run,
            Fail::usage(diagnostic),
            "Create a configuration with dots init or set DOTS_ROOT, then rerun dots status.",
        ));
    }
    let version = match config_commands::version(&ctx.env) {
        Ok(version) => version,
        Err(error) => {
            show_programs(None);
            return Ok(startup_error(
                run,
                error,
                "Check the dots installation, then rerun dots status.",
            ));
        }
    };
    let inventory = || show_programs(Some(&version));
    if mise_line.is_none() {
        inventory();
        let error = version_check
            .err()
            .unwrap_or_else(|| Fail::usage("could not run mise --version"));
        return Ok(startup_error(
            run,
            error,
            "Install a working mise or set DOTS_MISE_BIN, then rerun dots status.",
        ));
    }
    let (vars, selected) = match Vars::read(&ctx.root).and_then(|vars| {
        selection::read_with_profiles(&ctx.root, &ctx.env, &vars.profiles)
            .map_err(|error| {
                Fail::new(error.status, format!("{error}; check [vars] dots_profiles"))
            })
            .map(|selected| (vars, selected))
    }) {
        Ok(selection) => selection,
        Err(error) => {
            inventory();
            return Ok(startup_error(
                run,
                error,
                "Check dots_profiles and run dots profile --profile PROFILE --machine-id ID, then rerun dots status.",
            ));
        }
    };
    let mise = match Mise::with_selection_in_run(&run, selected.clone()) {
        Ok(mise) => mise,
        Err(error) => {
            inventory();
            return Ok(startup_error(
                run,
                error,
                "Check mise and the selected profile, then rerun dots status.",
            ));
        }
    };
    if run.cancelled() {
        return Ok(run.end(130));
    }
    let profile = selected.profile.as_deref().unwrap_or("not selected");
    let machine = selected.machine_id.as_deref().unwrap_or("not set");
    if ctx.flags.verbose {
        inventory();
    }
    let host = programs::probe_line(&run, Path::new("hostname"), &[])
        .unwrap_or_else(|| machine.to_owned());
    if run.cancelled() {
        return Ok(run.end(130));
    }
    println!("Host: {}  Profile: {}", one_line(&host), one_line(profile));
    println!("Machine ID: {}", one_line(machine));

    // Start in report order. Each worker returns data only, leaving terminal
    // output and issue recording to the caller, even on a partial failure.
    let source = run.start("Source");
    let failed = thread::scope(|scope| {
        let (run, mise) = (&run, &mise);
        let checks = [
            ("Packages", packages as Check),
            ("Tools", tools),
            ("Dotfiles and history", files),
        ]
        .map(|(name, read)| (run.start(name), scope.spawn(move || read(run, mise))));
        show_source(ctx, run, source, vars.source_repo);
        if !ctx.flags.verbose && !run.cancelled() {
            links(ctx, false).show(run, programs);
            run.finish(programs, Outcome::Completed);
        }
        let mut failed = false;
        for (stage, check) in checks {
            failed |= finish_section(run, stage, check.join().unwrap());
        }
        if !run.cancelled() {
            let stage = run.start("Installer exceptions");
            failed |= finish_section(
                run,
                stage,
                exceptions(run, selected.profile.as_deref().unwrap_or_default()),
            );
        }
        if !run.cancelled() {
            updates(run, mise);
        }
        failed
    });
    if !ctx.flags.verbose && !run.cancelled() {
        println!("Full inventory: dots --verbose status");
    }
    Ok(run.end(u8::from(failed)))
}

type Check = fn(&Run<'_>, &Mise<'_>) -> Result<Vec<Group>, Fail>;

fn finish_section(run: &Run<'_>, stage: StageId, result: Result<Vec<Group>, Fail>) -> bool {
    if run.cancelled() {
        run.finish(stage, Outcome::Cancelled);
        return false;
    }
    let outcome = match result {
        Ok(groups) => {
            for group in groups {
                group.show(run, stage);
            }
            Outcome::Completed
        }
        Err(error) => {
            eprintln!("dots: {error}");
            run.issue(
                stage,
                Issue::new(
                    error.to_string(),
                    "Review the output and rerun dots status.",
                ),
            );
            Outcome::Failed
        }
    };
    run.finish(stage, outcome);
    outcome == Outcome::Failed
}

fn links(ctx: &Ctx, verbose: bool) -> Group {
    let mut links_group = Group::new("Agent skill links", verbose);
    match skill::status(ctx) {
        skill::Status::Disabled => links_group.empty = "disabled",
        skill::Status::Links(links) if links.is_empty() => {
            links_group.empty = "no eligible agent directories"
        }
        skill::Status::Links(links) => {
            for (link, status) in links {
                let link = link.display().to_string();
                match status {
                    skill::LinkStatus::Owned(target) => {
                        links_group.add(&link, "linked", &target.display().to_string(), None)
                    }
                    skill::LinkStatus::UserProvided => {
                        links_group.add(&link, "user-provided", "existing entry", None)
                    }
                    skill::LinkStatus::Missing => links_group.add(
                        &link,
                        "missing",
                        "no link",
                        Some("Check the agent skill directory and its permissions."),
                    ),
                }
            }
        }
    }

    links_group
}

fn show_source(ctx: &Ctx, run: &Run<'_>, stage: StageId, expected: Option<RepoSetting>) {
    if run.cancelled() {
        return;
    }
    if ctx.flags.verbose {
        println!("Source");
    }
    let mut source = crate::sync::status::inspect(run, expected);
    if programs::find_program(&ctx.env, "git").is_none() {
        source.issue = Some(Issue::new(
            "Git is missing",
            "Install Git, then rerun dots status.",
        ));
    }
    let mut details = Vec::new();
    if let Some(origin) = &source.origin {
        details.push(format!("shared through {}", display_origin(origin)));
    } else if source.issue.is_none() {
        details.push("local-only".into());
    }
    if !source.branch.is_empty() {
        details.push(source.branch.clone());
    }
    let dirty = !source.edits.is_empty();
    if source.uncertain {
        details.push("possible edits (Git filters skipped)".into());
    } else if dirty {
        let n = source.edits.len();
        let unit = if n == 1 { "path" } else { "paths" };
        details.push(format!("uncommitted edits ({n} {unit})"));
    }
    if source.branch == "dev" && source.origin.is_some() && source.issue.is_none() {
        details.push(source.unpushed_summary());
    }
    if run.cancelled() {
        return;
    }
    if let Some(issue) = source.issue {
        details.push(issue.diagnostic.clone());
        row(
            "repository",
            "attention",
            &details.join("; "),
            Some(&issue.next),
        );
        run.issue(stage, issue);
        run.finish(stage, Outcome::Deferred);
        return;
    }
    let action = if source.uncertain || source.origin.is_none() {
        dirty.then_some("Review edits with git status in the configuration directory.")
    } else if source.branch == "main" {
        Some("Run dots sync to switch to dev.")
    } else if dirty || source.ahead != Some(0) {
        Some("Run dots sync.")
    } else {
        None
    };
    row(
        "repository",
        if action.is_some() { "attention" } else { "ok" },
        &details.join("; "),
        action,
    );
    if let Some(next) = action {
        run.issue(stage, Issue::new("Review configuration changes.", next));
    }
    run.finish(stage, Outcome::Completed);
}

fn display_origin(origin: &str) -> String {
    if RepoSetting::parse(origin).is_err() {
        return "origin".into();
    }
    let address = origin.split(['?', '#']).next().unwrap_or_default();
    if let Some((scheme, location)) = address.split_once("://") {
        let (authority, path) = location.split_once('/').unwrap_or((location, ""));
        let host = authority.rsplit('@').next().unwrap_or_default();
        return format!("{scheme}://{host}/{path}");
    }
    address.rsplit('@').next().unwrap_or_default().into()
}

fn packages(run: &Run<'_>, mise: &Mise<'_>) -> Result<Vec<Group>, Fail> {
    let mut group = Group::new("Packages", run.ctx().flags.verbose);
    let scope = packages::Scope::read(run, mise)?;
    let state = scope.status(run, mise, false)?;
    for (manager, records) in state {
        let mut items = BTreeMap::new();
        for package in &records.packages {
            items.insert(&package.package, package);
        }
        for (name, package) in items {
            let label = format!("{manager}:{name}");
            let state = item_state(&package.state);
            let summary = (!package.installed_version.is_empty())
                .then_some(package.installed_version.as_str())
                .or(package.reason.as_deref())
                .or(records.reason.as_deref())
                .unwrap_or(&package.state);
            group.add(
                &label,
                state,
                summary,
                action_for(state, "Review package status, then run dots status."),
            );
        }
    }
    Ok(vec![group])
}

#[derive(Deserialize)]
struct Tool {
    #[serde(default = "active")]
    active: bool,
    installed: Option<bool>,
    requested_version: Option<String>,
    version: Option<String>,
}

fn active() -> bool {
    true
}

fn tools(run: &Run<'_>, mise: &Mise<'_>) -> Result<Vec<Group>, Fail> {
    let mut group = Group::new("Tools", run.ctx().flags.verbose);
    let command = mise.command_in_run(run, ["ls", "--current", "--json"])?;
    let tools: BTreeMap<String, Vec<Tool>> = read_json(run, command, "inspect declared tools")?;
    let mut active = BTreeMap::new();
    for (name, records) in tools {
        for tool in records
            .into_iter()
            .filter(|tool| tool.active || tool.installed == Some(false))
        {
            let version = tool
                .requested_version
                .as_deref()
                .or(tool.version.as_deref())
                .unwrap_or("unknown");
            active.insert(format!("{name}@{version}"), tool);
        }
    }
    for (name, tool) in active {
        let state = match tool.installed {
            Some(true) => "ok",
            Some(false) => "missing",
            None => "unknown",
        };
        group.add(
            &name,
            state,
            tool.version.as_deref().unwrap_or("version unavailable"),
            action_for(state, "Install the selected tools with dots up."),
        );
    }
    Ok(vec![group])
}

#[derive(Deserialize)]
struct FileState {
    target: Option<String>,
    path: Option<String>,
    state: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Files {
    files: Vec<FileState>,
    edits: Vec<FileState>,
    orphaned: Vec<FileState>,
    history: Option<History>,
}

#[derive(Deserialize)]
struct History {
    enabled: Option<bool>,
    watcher: Option<String>,
    unavailable: Option<String>,
    sync: Option<HistorySync>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct HistorySync {
    conflicts: Vec<serde::de::IgnoredAny>,
    pending_applications: Vec<serde::de::IgnoredAny>,
    last_error: Option<serde::de::IgnoredAny>,
    application_failure: Option<serde::de::IgnoredAny>,
    validation_error: Option<serde::de::IgnoredAny>,
}

fn files(run: &Run<'_>, mise: &Mise<'_>) -> Result<Vec<Group>, Fail> {
    let mut group = Group::new("Dotfiles", run.ctx().flags.verbose);
    let command = mise.command_in_run(run, ["bootstrap", "dotfiles", "status", "--json"])?;
    let data: Files = read_json(run, command, "inspect dotfiles and history")?;
    let mut files = BTreeMap::new();
    for file in data
        .files
        .into_iter()
        .chain(data.edits)
        .chain(data.orphaned)
    {
        if let Some(path) = file.target.or(file.path) {
            files
                .entry(path)
                .or_insert_with(|| file.state.unwrap_or_else(|| "unknown".into()));
        }
    }
    for (name, summary) in files {
        let state = item_state(&summary);
        group.add(
            &name,
            state,
            &summary,
            action_for(state, "Review the declaration and run dots status again."),
        );
    }

    let files = group;
    let mut group = Group::new("History", run.ctx().flags.verbose);
    let Some(history) = data.history else {
        group.empty = "unavailable";
        return Ok(vec![files, group]);
    };
    let (state, summary) = if history.unavailable.is_some() {
        ("attention", "unavailable")
    } else {
        match history.enabled {
            Some(true) => ("ok", "enabled"),
            Some(false) => ("skipped", "disabled"),
            None => ("unknown", "unavailable"),
        }
    };
    group.add(
        "settings history",
        state,
        summary,
        action_for(state, "Review history status before running dots backup."),
    );
    if let Some(watcher) = history.watcher {
        let state = match watcher.as_str() {
            "watching" | "service-watching" | "running" => "ok",
            "not-watching" | "service-not-watching" | "degraded" => "attention",
            "not-declared" => "skipped",
            _ => "unknown",
        };
        group.add(
            "watcher",
            state,
            &watcher,
            action_for(
                state,
                "Review the watcher before relying on it to save changes.",
            ),
        );
    }
    if let Some(sync) = history.sync {
        let problems = sync.last_error.is_some()
            || sync.application_failure.is_some()
            || sync.validation_error.is_some()
            || !sync.conflicts.is_empty()
            || !sync.pending_applications.is_empty();
        let state = if problems { "attention" } else { "ok" };
        let counts = format!(
            "{} conflicts, {} pending applications",
            sync.conflicts.len(),
            sync.pending_applications.len()
        );
        group.add(
            "synchronization",
            state,
            &counts,
            action_for(
                state,
                "Review history status before the next synchronization.",
            ),
        );
    }
    Ok(vec![files, group])
}

fn exceptions(run: &Run<'_>, profile: &str) -> Result<Vec<Group>, Fail> {
    let mut group = Group::new("Installer exceptions", run.ctx().flags.verbose);
    let manifest = Exceptions::read(&run.ctx().root)?;
    let mut rows = BTreeMap::new();
    for recipe in manifest.selected(profile)? {
        rows.entry(recipe.name.as_str())
            .and_modify(|install_only| *install_only |= recipe.install_only)
            .or_insert(recipe.install_only);
    }
    for (name, install_only) in rows {
        group.add(
            name,
            "ok",
            if install_only {
                "ready, install-only"
            } else {
                "ready"
            },
            None,
        );
    }
    Ok(vec![group])
}

/// The schedule, and a saved `dots up` that wants a look. Informational: neither
/// makes status fail.
fn updates(run: &Run<'_>, mise: &Mise<'_>) {
    let ctx = run.ctx();
    let mut group = Group::new("Updates", ctx.flags.verbose);
    if ctx.flags.verbose {
        let schedule = mise
            .command_in_run(run, ["config", "ls", "--json"])
            .and_then(|command| read_json(run, command, "inspect the update schedule"))
            .and_then(|listing| crate::auto_update::schedule(ctx, &listing));
        match schedule {
            Ok((true, text)) => {
                let state = if text == "off" { "skipped" } else { "ok" };
                group.add("schedule", state, &text, None);
            }
            Ok((false, text)) => group.add(
                "schedule",
                "attention",
                &text,
                Some("Run dots auto-update HH:MM to install the schedule."),
            ),
            Err(error) => group.add("schedule", "unknown", &error.to_string(), None),
        }
    }
    let last = report::latest(&ctx.env, Command::Up)
        .ok()
        .flatten()
        .filter(|report| report.status != 0 || crate::ui::needs_attention(report));
    if let Some(last) = last {
        let problem = if last.status == 0 {
            "needs attention"
        } else {
            "failed"
        };
        let age = age(report::timestamp().saturating_sub(last.finished_at_ms));
        group.add(
            "last dots up",
            "attention",
            &format!("{problem}, {age}"),
            Some("dots up --last"),
        );
    }
    if group.counts.is_empty() || run.cancelled() {
        return;
    }
    let stage = run.start("Updates");
    group.show(run, stage);
    run.finish(stage, Outcome::Completed);
}

fn age(milliseconds: u64) -> String {
    let minutes = milliseconds / 60_000;
    let (count, unit) = match minutes {
        0 => return "just now".into(),
        1..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} ago")
}

fn item_state(value: &str) -> &'static str {
    match value {
        "applied" | "tracked" | "present" | "installed" | "ok" | "ready" | "satisfied" | "set"
        | "current" | "absent" => "ok",
        "missing" | "source_missing" | "source-missing" | "not_installed" | "not-installed" => {
            "missing"
        }
        "differs" | "drift" | "orphaned" | "orphaned_changed" | "would_remove" => "drift",
        "error" | "failed" => "failed",
        "skipped" => "skipped",
        "attention" => "attention",
        _ => "unknown",
    }
}

fn action_for(state: &str, action: &'static str) -> Option<&'static str> {
    match state {
        "missing" | "drift" | "attention" | "failed" => Some(action),
        "unknown" => Some("Check the details with dots --verbose status."),
        _ => None,
    }
}

struct Group {
    title: &'static str,
    empty: &'static str,
    verbose: bool,
    rows: Vec<String>,
    actions: Vec<&'static str>,
    counts: BTreeMap<&'static str, usize>,
    attention: usize,
}

impl Group {
    fn new(title: &'static str, verbose: bool) -> Self {
        Self {
            title,
            empty: "none declared",
            verbose,
            rows: Vec::new(),
            actions: Vec::new(),
            counts: BTreeMap::new(),
            attention: 0,
        }
    }

    fn add(
        &mut self,
        name: &str,
        state: &'static str,
        summary: &str,
        action: Option<&'static str>,
    ) {
        *self.counts.entry(state).or_default() += 1;
        if let Some(next) = action {
            self.attention += 1;
            if !self.actions.contains(&next) {
                self.actions.push(next);
            }
        }
        if self.verbose {
            self.rows.push(format_row(name, state, summary, action));
        } else if action.is_some() && self.rows.len() < 3 {
            self.rows.push(format_row(name, state, summary, None));
        }
    }

    fn summary(&self) -> String {
        if self.counts.is_empty() {
            return self.empty.to_owned();
        }
        self.counts
            .iter()
            .map(|(state, count)| format!("{count} {state}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn show(&self, run: &Run<'_>, stage: StageId) {
        if self.attention > 0 {
            run.issue(
                stage,
                Issue::new(
                    format!("{}: {}", self.title, self.summary()),
                    self.actions.join(" "),
                ),
            );
        }
        if self.verbose {
            println!("{}", self.title);
            if self.rows.is_empty() {
                println!("  {}", self.empty);
            }
        } else {
            println!("{}: {}", self.title, self.summary());
        }
        for row in &self.rows {
            println!("{row}");
        }
        if !self.verbose {
            if self.attention > self.rows.len() {
                println!(
                    "  … {} more needing attention",
                    self.attention - self.rows.len()
                );
            }
            for next in &self.actions {
                println!("    {next}");
            }
        }
    }
}

fn row(name: &str, status: &str, summary: &str, action: Option<&str>) {
    println!("{}", format_row(name, status, summary, action));
}

fn format_row(name: &str, status: &str, summary: &str, action: Option<&str>) -> String {
    let mut line = format!(
        "  {} — {} — {}",
        one_line(name),
        one_line(status),
        one_line(summary)
    );
    if let Some(action) = action {
        line.push_str(&format!("\n    {}", one_line(action)));
    }
    line
}

fn one_line(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if crate::ui::needs_terminal_escape(c) {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_display_never_includes_url_credentials_or_query() {
        assert_eq!(
            display_origin("https://token@example.invalid/a.git"),
            "origin"
        );
        assert_eq!(
            display_origin("ssh://name@example.invalid/a.git?view=1"),
            "ssh://example.invalid/a.git"
        );
        assert_eq!(
            display_origin("git@example.invalid:a.git"),
            "example.invalid:a.git"
        );
    }

    #[test]
    fn report_age_uses_the_largest_whole_unit() {
        for (minutes, text) in [
            (0, "just now"),
            (1, "1 minute ago"),
            (59, "59 minutes ago"),
            (60, "1 hour ago"),
            (1439, "23 hours ago"),
            (2880, "2 days ago"),
        ] {
            assert_eq!(age(minutes * 60_000), text);
        }
    }

    #[test]
    fn status_fields_fit_on_one_line() {
        assert_eq!(
            one_line(" tool\titem\u{1b}\nversion\u{202e}1\u{2028}2 "),
            "tool item  version 1 2"
        );
    }
}
