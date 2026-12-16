//! Optional version probes are only useful when printing the inventory.
use std::path::{Path, PathBuf};
use std::thread;

use crate::Env;
use crate::process::{Cwd, is_executable, mise_binary};
use crate::run::Run;

use super::{format_row, one_line};

struct Program {
    name: &'static str,
    version_arg: &'static str,
    used_by: &'static str,
}

const PROGRAMS: &[Program] = &[
    Program {
        name: "mise",
        version_arg: "--version",
        used_by: "commands that read the configuration through mise",
    },
    Program {
        name: "git",
        version_arg: "--version",
        used_by: "init, sync, up (sync), backup, restore, bootstrap, add FILE",
    },
    Program {
        name: "gitleaks",
        version_arg: "version",
        used_by: "sync, up (sharing), sync --last (patches)",
    },
    Program {
        name: "age",
        version_arg: "--version",
        used_by: "bundle, bootstrap (bundle), enroll-history, backup, restore",
    },
    Program {
        name: "age-keygen",
        version_arg: "--version",
        used_by: "bundle, bootstrap (bundle), enroll-history, backup, restore",
    },
    Program {
        name: "ssh",
        version_arg: "-V",
        used_by: "remote",
    },
    Program {
        name: "gh",
        version_arg: "--version",
        used_by: "init (remote offer)",
    },
    Program {
        name: "brew",
        version_arg: "--version",
        used_by: "brew and brew:/brew-cask: declarations (macOS)",
    },
    Program {
        name: "apt",
        version_arg: "--version",
        used_by: "apt: declarations",
    },
    Program {
        name: "dnf",
        version_arg: "--version",
        used_by: "dnf: declarations",
    },
    Program {
        name: "pacman",
        version_arg: "--version",
        used_by: "pacman: declarations",
    },
    Program {
        name: "apk",
        version_arg: "--version",
        used_by: "apk: declarations",
    },
    Program {
        name: "mas",
        version_arg: "version",
        used_by: "mas: declarations",
    },
];

pub(super) fn show(run: &Run<'_>, mise: Option<&str>) {
    println!("Programs");
    // Run at most four optional commands at a time. Only the caller writes.
    for batch in PROGRAMS.chunks(4) {
        if run.cancelled() {
            break;
        }
        thread::scope(|scope| {
            let rows: Vec<_> = batch
                .iter()
                .map(|program| scope.spawn(move || program.row(run, mise)))
                .collect();
            for row in rows {
                println!("{}", row.join().unwrap());
            }
        });
    }
}

impl Program {
    fn row(&self, run: &Run<'_>, mise: Option<&str>) -> String {
        let env = &run.ctx().env;
        let path = match self.name {
            "mise" => mise_binary(env).ok(),
            "gitleaks" | "age" | "age-keygen" => {
                Some(run.tool(self.name)).filter(|path| path.is_absolute())
            }
            name => find_program(env, name),
        };
        let summary = if let Some(path) = path {
            let version = if self.name == "mise" {
                mise.map(str::to_owned)
            } else {
                probe_line(run, &path, &[self.version_arg])
            };
            format!(
                "found, {}",
                version.as_deref().unwrap_or("version unavailable")
            )
        } else {
            "missing".into()
        };
        format_row(
            self.name,
            &summary,
            &format!("needed by {}", self.used_by),
            None,
        )
    }
}

pub(super) fn find_program(env: &Env, program: &str) -> Option<PathBuf> {
    let search = env
        .get("PATH")
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|path| env.cwd().join(path).join(program));
    let fallback = (cfg!(target_os = "macos") && program == "brew").then_some([
        PathBuf::from("/opt/homebrew/bin/brew"),
        PathBuf::from("/usr/local/bin/brew"),
    ]);
    search
        .chain(fallback.into_iter().flatten())
        .find(|path| is_executable(path))
}

pub(super) fn probe_line(run: &Run<'_>, program: &Path, args: &[&str]) -> Option<String> {
    let mut command = run
        .ctx()
        .command_with_profile(program, Cwd::Caller, "".as_ref())
        .ok()?;
    command.args(args);
    first_line(run.probe(command).ok()?)
}

pub(super) fn first_line(output: std::process::Output) -> Option<String> {
    if !output.status.success() {
        return None;
    }
    [output.stdout, output.stderr].iter().find_map(|bytes| {
        String::from_utf8_lossy(bytes)
            .lines()
            .map(one_line)
            .find(|line| !line.is_empty())
    })
}
