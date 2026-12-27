use super::*;
use crate::config::Root;
use std::os::unix::fs::symlink;

#[test]
fn mise_minimum_probe_is_shared_by_fresh_instances_and_keyed_by_executable() {
    let fixture = tempfile::tempdir().unwrap();
    let dir = fixture.path().canonicalize().unwrap();
    fs::write(
        dir.join("config.toml"),
        "[vars]\ndots_profiles = 'default'\n",
    )
    .unwrap();
    let trace = dir.join("trace");
    let executable = |name, version| {
        let path = dir.join(name);
        fs::write(
            &path,
            format!("#!/bin/sh\necho {version} >> \"$PROBE_TRACE\"\necho {version}\n"),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    let first = executable("mise-first", "2026.11.9");
    let old = executable("mise-old", "2026.11.7");
    let alias = dir.join("mise-alias");
    symlink(&first, &alias).unwrap();
    let env = Env {
        vars: [
            ("DOTS_MISE_BIN".into(), first.as_os_str().into()),
            ("HOME".into(), dir.as_os_str().into()),
            ("PROBE_TRACE".into(), trace.as_os_str().into()),
        ]
        .into(),
        cwd: dir.clone(),
    };
    let root = Root::from_dir(&env, &dir).unwrap();
    let mut ctx = Ctx {
        env,
        root,
        flags: Default::default(),
    };

    assert_eq!(require_mise(&ctx.env).unwrap(), first);
    for _ in 0..2 {
        assert_eq!(Mise::new(&ctx).unwrap().binary, first);
    }
    ctx.env.vars.insert("DOTS_MISE_BIN".into(), alias.into());
    assert_eq!(Mise::new(&ctx).unwrap().binary, dir.join("mise-alias"));
    assert_eq!(fs::read_to_string(&trace).unwrap(), "2026.11.9\n");

    ctx.env
        .vars
        .insert("DOTS_MISE_BIN".into(), old.clone().into());
    for _ in 0..2 {
        let error = Mise::new(&ctx).err().unwrap();
        assert!(error.diagnostic.contains("mise 2026.11.7 is too old"));
        assert!(error.diagnostic.contains(&format!("{old:?}")));
    }
    fs::rename(executable("replacement", "2026.11.10"), &old).unwrap();
    assert_eq!(Mise::new(&ctx).unwrap().binary, old);
    assert_eq!(
        fs::read_to_string(trace).unwrap(),
        "2026.11.9\n2026.11.7\n2026.11.10\n"
    );
}

#[test]
fn offline_questions_fall_back_only_when_mise_may_need_the_network() {
    let fixture = tempfile::tempdir().unwrap();
    let dir = fixture.path().canonicalize().unwrap();
    let node = dir.join("data/installs/node/1.7.1/bin/node");
    fs::create_dir_all(node.parent().unwrap()).unwrap();
    fs::write(&node, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&node, fs::Permissions::from_mode(0o700)).unwrap();
    let command = |args: &[&str]| {
        let mut command = Command::new("mise");
        command
            .args(args)
            .current_dir(&dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &dir)
            .env("MISE_CONFIG_DIR", &dir)
            .env("MISE_CEILING_PATHS", &dir)
            .env("MISE_TRUSTED_CONFIG_PATHS", &dir);
        for name in [
            "CACHE",
            "DATA",
            "STATE",
            "TMP",
            "SYSTEM_CONFIG",
            "SYSTEM_DATA",
        ] {
            command.env(format!("MISE_{name}_DIR"), dir.join(name.to_lowercase()));
        }
        command
    };
    // Real mise answers offline; a second question is counted, never run.
    let asked = |config: &str, args: &[&str]| {
        fs::write(dir.join("config.toml"), config).unwrap();
        let count = std::cell::Cell::new(0);
        let output = ask_offline(
            || Ok(command(args)),
            |mut probe| {
                count.set(count.get() + 1);
                let offline = probe.get_envs().any(|(key, _)| key == "MISE_OFFLINE");
                assert_eq!(offline, count.get() == 1);
                if offline {
                    probe.output()
                } else {
                    Command::new("true").output()
                }
            },
        )
        .unwrap()
        .unwrap();
        (count.get(), String::from_utf8(output.stdout).unwrap())
    };

    let latest = "[tools]\nnode = 'latest'\nfd = 'latest'\n";
    let path = format!("{}\n", node.display());
    assert_eq!(asked(latest, &["which", "node"]), (1, path));
    assert_eq!(asked(latest, &["which", "ruby"]), (1, String::new()));
    let (count, tools) = asked(latest, &["ls", "--current", "--json"]);
    assert_eq!(count, 1);
    assert!(tools.contains("1.7.1"), "{tools}");

    let earlier = "[tools]\nnode = 'sub-1:latest'\n";
    assert_eq!(asked(earlier, &["which", "node"]).0, 2);
    assert_eq!(asked(earlier, &["ls", "--current", "--json"]).0, 2);
    let online = "[tools]\nnode = '{{ exec(command=\"test -z $MISE_OFFLINE\") }}'\n";
    assert_eq!(asked(online, &["which", "node"]).0, 2);
}
