use std::fs;
use std::path::Path;

use crate::config::passive;
use crate::{Ctx, Fail, history, hooks, sync};
use toml_edit::Item;

use super::Config;

const INSTALL: &str = "install or update if eligible";
const EXISTS: &str = "exists, apply if needed";

pub(super) fn show(ctx: &Ctx, mut config: Config, mas: bool) -> Result<u8, Fail> {
    let selected = &config.selected.active_environments();
    let hooks = hooks::list(
        &ctx.root,
        hooks::Dir::Update,
        &config.vars,
        config.profile(),
    )?;
    println!("dots up --dry-run · local preview · no changes");
    println!(
        "Configuration: {:?} (environments: {:?})",
        ctx.root.path(),
        selected
    );
    println!("Checkpoint tracked settings before and after the update, if any.");
    let source = sync::status::preview(ctx, config.vars.source_repo.take());
    if let Some(issue) = source.issue {
        println!("Sync needs attention: {}", issue.diagnostic);
        println!("  Next: {}", issue.next);
    } else if source.branch.is_empty() {
        println!("Sync would defer: configuration is outside a Git checkout.");
        println!("  Next: {}", sync::GUIDE);
    } else if source.origin.is_none() {
        println!("Sync: skipped (local only). Apply dotfiles locally.");
    } else {
        println!("Sync: remote changes unknown. Sync may change the plan and apply dotfiles.");
        if source.branch == "dev" {
            println!("  {}", source.unpushed_summary());
        }
        if source.edits.is_empty() {
            println!("  No public working tree edits found.");
        } else {
            println!("  Possible edits sync may share after checks (Git filters skipped):");
            for path in source.edits {
                println!("    {path:?}");
            }
        }
    }

    println!("Local declarations (before mise resolves overrides and templates):");
    let mut summarized = false;
    for file in history::config_files(ctx.root.path(), selected, &ctx.env)? {
        if !file
            .try_exists()
            .map_err(|e| Fail::new(1, format!("{file:?}: {e}")))?
        {
            continue;
        }
        let doc = passive::toml(&file)?;
        let mut heading = true;
        for (kind, section) in [
            (
                "Package",
                doc.get("bootstrap").and_then(|b| b.get("packages")),
            ),
            ("Tool", doc.get("tools")),
            ("Dotfile", doc.get("dotfiles")),
        ] {
            let Some(section) = section else { continue };
            let table = section.as_table_like().ok_or_else(|| {
                Fail::usage(format!("{kind} declarations in {file:?} must be a table"))
            })?;
            let routine = if kind == "Dotfile" { EXISTS } else { INSTALL };
            let mut rows = Vec::new();
            for (name, value) in table.iter() {
                if heading {
                    println!(
                        "  {:?}",
                        file.strip_prefix(ctx.root.path()).unwrap_or(&file)
                    );
                    heading = false;
                }
                let action = match kind {
                    "Dotfile" => dotfile(ctx, name, value),
                    "Package" if name.starts_with("mas:") && !mas => "skip without --mas",
                    "Package" if name.starts_with("mas:") && !cfg!(target_os = "macos") => {
                        "macOS only"
                    }
                    "Package"
                        if config
                            .exceptions
                            .held_by_for(name, config.profile())
                            .is_some() =>
                    {
                        "held by installer exception"
                    }
                    "Package" if value.get("state").and_then(Item::as_str) == Some("absent") => {
                        if name.starts_with("mas:") {
                            "remove manually if installed"
                        } else {
                            "ensure absent"
                        }
                    }
                    _ => INSTALL,
                };
                rows.push((name, action));
            }
            let names = rows
                .iter()
                .filter_map(|&(name, action)| (action == routine).then_some(name));
            let count = names.clone().count();
            let compact = !ctx.flags.verbose && count > 6;
            if compact {
                let examples = names
                    .take(3)
                    .map(|name| format!("{name:?}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                println!("    {kind} declarations: {count} routine · {routine} · e.g. {examples}");
                summarized = true;
            }
            for (name, action) in rows {
                if !compact || action != routine {
                    println!("    {kind} {name:?} · {action}");
                }
            }
        }
    }
    if summarized {
        let flag = if mas { " --mas" } else { "" };
        println!("All declarations: dots --verbose up --dry-run{flag}");
    }
    if mas && cfg!(target_os = "macos") {
        println!("Include eligible Mac App Store updates on macOS.");
    }
    println!("Installed state and exact upgrades (including mise and dots) unknown.");
    println!("Selected scripts (effects unknown, none executed):");
    for recipe in config.exceptions.selected_rows(config.profile()) {
        let flag = if recipe.install_only {
            " --install-only"
        } else {
            ""
        };
        println!("  Installer exception: {}{flag}", recipe.name);
    }
    for hook in hooks {
        println!(
            "  Update hook: {:?}",
            hook.path.file_name().unwrap_or_default()
        );
    }
    Ok(0)
}

fn dotfile(ctx: &Ctx, name: &str, value: &Item) -> &'static str {
    match value.get("mode").and_then(Item::as_str) {
        Some("absent") => return "ensure absent",
        Some("track" | "track-local") => return "track settings",
        _ => {}
    }
    let path = Path::new(name);
    let target = if let (Ok(relative), Some(home)) = (path.strip_prefix("~"), ctx.env.home()) {
        home.join(relative)
    } else {
        path.to_owned()
    };
    if !target.is_absolute() || name.contains("{{") {
        return "target unknown";
    }
    match fs::symlink_metadata(target) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => "missing, may create",
        Ok(_) => EXISTS,
        Err(_) => "target unknown",
    }
}
