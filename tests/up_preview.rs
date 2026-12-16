mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use support::World;

fn git(world: &World, args: &[&str]) {
    let output = world.git().args(args).output().unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn preview(world: &World, args: &[&str]) -> String {
    let output = world
        .dots()
        .args(args)
        .env_remove("DOTS_SKILL_LINKS")
        .env("SETUP_PROFILE", "laptop")
        .env("DOTS_MISE_BIN", world.root().join("trap"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn new_up_preview_reports_shared_candidates_without_writing() {
    let world = World::new();
    let root = world.root();
    fs::create_dir(world.home().join(".codex")).unwrap();
    for file in [
        "trap",
        "dots/hooks/update.d/10-Greeting",
        "dots/exceptions/example-app",
    ] {
        let path = root.join(file);
        fs::write(&path, "#!/bin/sh\ntouch \"$HOME/ran\"\nexit 1\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(&world, &["init", "-b", "dev"]);
    let origin = world.set_source_origin(&world.bare_remote("origin"), "example/dotfiles");
    let config = root.join("config.toml");
    fs::write(
        &config,
        fs::read_to_string(&config)
            .unwrap()
            .replace("example/dotfiles\"", &format!("{origin}\"")),
    )
    .unwrap();
    fs::write(root.join(".gitattributes"), "*.toml filter=trap\n").unwrap();
    git(&world, &["add", "."]);
    git(&world, &["commit", "-m", "fixture"]);
    git(&world, &["commit", "--allow-empty", "-m", "local"]);
    git(&world, &["config", "filter.trap.clean", "./trap"]);
    git(&world, &["config", "filter.trap.required", "true"]);
    git(&world, &["config", "core.fsmonitor", "./trap"]);
    fs::write(
        root.join("config.laptop.toml"),
        "[tools]\nripgrep='latest'\n[bootstrap.packages]\n'brew:old'={state='absent'}\n",
    )
    .unwrap();
    fs::write(root.join("config.local.toml"), "").unwrap();
    fs::write(root.join("new-file"), "private contents").unwrap();
    let index = fs::read(root.join(".git/index")).unwrap();
    assert!(preview(&world, &["up", "--dry-run", "--help"]).contains("--dry-run"));
    let output = preview(&world, &["update", "--dry-run", "--mas", "--plain"]);
    for item in [
        "unpushed count unknown",
        "may share",
        "config.laptop.toml",
        "new-file",
        "jq",
        "ripgrep",
        "brew:old",
        "absent",
        "~/.config/example/settings.toml",
        "missing",
        "example-app",
        "10-Greeting",
        "unknown",
    ] {
        assert!(output.contains(item), "{item}: {output}");
    }
    for item in ["private contents", "config.local.toml", "Server-backups"] {
        assert!(!output.contains(item), "{output}");
    }
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
    assert!(!root.join(".git/FETCH_HEAD").exists());
    for path in [
        "ran",
        ".config/example",
        ".local/state/dots",
        ".codex/skills",
        ".agents/skills",
    ] {
        assert!(!world.home().join(path).exists(), "{path}");
    }
    git(&world, &["update-ref", "refs/remotes/origin/dev", "HEAD^"]);
    let local = preview(&world, &["up", "--dry-run"]);
    assert!(
        local.contains("1 unpushed commit vs cached origin/dev"),
        "{local}"
    );
    git(&world, &["branch", "-m", "main"]);
    git(&world, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let blocked = preview(&world, &["up", "--dry-run"]);
    assert!(blocked.contains("cannot switch main to dev"), "{blocked}");
    assert!(!blocked.contains("may share"), "{blocked}");
    assert!(
        blocked.contains("Next: Review local edits and branches"),
        "{blocked}"
    );
    assert!(!world.home().join("ran").exists());
}

#[test]
fn new_up_preview_local_and_last_are_separate() {
    let world = World::new();
    fs::write(
        world.root().join("config.toml"),
        "[vars]\ndots_profiles='laptop server'\n[dotfiles]\n'~/.retired'={mode='absent'}\n[bootstrap.packages]\n'mas:123'={state='absent'}\n",
    )
    .unwrap();
    let outside = preview(&world, &["up", "--dry-run"]);
    assert!(
        outside.contains("Next: Use a plain Git dev checkout"),
        "{outside}"
    );
    git(&world, &["init", "-b", "main"]);
    git(&world, &["add", "."]);
    git(&world, &["commit", "-m", "fixture"]);
    let output = preview(&world, &["--verbose", "up", "--dry-run"]);
    assert!(output.contains("local only"), "{output}");
    assert!(
        output.contains("Dotfile \"~/.retired\" · ensure absent"),
        "{output}"
    );
    assert!(!output.contains("may share"), "{output}");
    assert!(output.contains("skip without --mas"), "{output}");
    let mas = preview(&world, &["up", "--dry-run", "--mas"]);
    let expected = if cfg!(target_os = "macos") {
        "remove manually if installed"
    } else {
        "macOS only"
    };
    assert!(mas.contains(expected), "{mas}");
    for args in [
        ["up", "--dry-run", "--last"],
        ["update", "--last", "--dry-run"],
    ] {
        assert_eq!(
            world.dots().args(args).output().unwrap().status.code(),
            Some(2)
        );
    }
}

#[test]
fn new_up_preview_summarizes_only_routine_declarations_per_file() {
    let world = World::new();
    let root = world.root();
    fs::write(
        root.join("dots/exceptions.tsv"),
        "laptop\texample-app\thold=brew:held\n",
    )
    .unwrap();
    let mut config = String::from(
        "[bootstrap.packages]\n'brew:held'={}\n'brew:old'={state='absent'}\n'mas:123'={state='absent'}\n",
    );
    for i in 1..=8 {
        config.push_str(&format!("'brew:p{i}'={{}}\n"));
    }
    config.push_str("[tools]\n");
    for i in 1..=8 {
        config.push_str(&format!("tool{i}='private-version'\n"));
    }
    config.push_str("[dotfiles]\n'~/.gone'={mode='absent'}\n'relative'={}\n");
    for i in 1..=8 {
        fs::write(world.home().join(format!(".d{i}")), "private contents").unwrap();
        config.push_str(&format!("'~/.d{i}'={{source='private-source'}}\n"));
    }
    let file = root.join("config.laptop.toml");
    fs::write(&file, &config).unwrap();
    let short = preview(&world, &["up", "--dry-run"]);
    assert!(short.contains("Package \"mas:123\" · skip without --mas"));
    assert!(
        short
            .lines()
            .any(|line| line == "All declarations: dots --verbose up --dry-run")
    );
    let mas = preview(&world, &["up", "--dry-run", "--mas"]);
    assert_eq!(
        mas.matches("All declarations: dots --verbose up --dry-run --mas")
            .count(),
        1
    );
    let full = preview(&world, &["--verbose", "up", "--dry-run", "--mas"]);
    assert!(!full.contains("All declarations:"));
    for (kind, prefix) in [("Package", "brew:p"), ("Tool", "tool"), ("Dotfile", "~/.d")] {
        assert!(
            mas.contains(&format!("{kind} declarations: 8 routine ·")),
            "{mas}"
        );
        for i in 1..=8 {
            let name = format!("\"{prefix}{i}\"");
            assert_eq!(mas.contains(&name), i <= 3);
            assert!(full.contains(&format!("{kind} {name} ·")));
        }
    }
    for output in [&short, &mas, &full] {
        for item in [
            "Tool \"jq\"",
            "missing, may create",
            "held by installer exception",
            "brew:old\" · ensure absent",
            "~/.gone\" · ensure absent",
            "target unknown",
            "Installer exception: example-app",
            "Update hook: \"10-Greeting\"",
        ] {
            assert!(output.contains(item), "{item}: {output}");
        }
        for secret in ["private-version", "private-source", "private contents"] {
            assert!(!output.contains(secret));
        }
    }
    assert_eq!(fs::read_to_string(file).unwrap(), config);
    assert!(!world.home().join(".config/example").exists());
    assert!(!world.home().join(".local/state/dots").exists());
}
