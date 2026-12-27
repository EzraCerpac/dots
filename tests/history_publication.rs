mod support;

#[path = "../src/history/publication.rs"]
mod publication;

use std::fs;
use std::io::{self, Read, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

use dots_cli::{Fail, config};
use nix::libc;
use publication::{GitAccess, HttpPolicy, git_environment, git_parameters};
use support::{FixtureCommand, World};

const BRANCH: &str = "host-fixture";
const REMOTE_REF: &str = "refs/heads/host-fixture";
const UNSCOPED: &str = "home/fixture/payload";
const HOST_SCOPED: &str = "home@host-fixture/fixture/payload";
const PAYLOAD: &str = "synthetic checkpoint publication marker\n";

struct History {
    world: World,
    store: PathBuf,
    remote: PathBuf,
    origin: String,
    recipient: String,
    environment: Vec<(&'static str, &'static str)>,
}

impl History {
    fn new() -> Self {
        let world = World::new();
        let base = world.base();
        let store = base.join("mise/state/history/repo.git");
        let remote = world.bare_remote("state-origin.git");
        let origin = format!("file://{}", remote.display());
        fs::create_dir(base.join("git-template")).unwrap();
        let mut history = Self {
            world,
            store,
            remote,
            origin,
            recipient: String::new(),
            environment: Vec::new(),
        };
        let key = history.world.home().join("throwaway-age-key");
        ok(history.command("age-keygen").arg("-o").arg(&key));
        history.recipient = text(ok(history.command("age-keygen").arg("-y").arg(&key)));
        let live = history.world.home().join("fixture/payload");
        fs::create_dir(live.parent().unwrap()).unwrap();
        fs::write(&live, PAYLOAD).unwrap();
        fs::set_permissions(&live, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(history.world.root().join("config.laptop.toml"), "").unwrap();
        fs::write(
            history.world.root().join("config.local.toml"),
            format!(
                "[env]\nSETUP_PROFILE = \"laptop\"\nSETUP_MACHINE_ID = \"fixture\"\n\
                 [settings.history]\nsync = \"manual\"\nallow_plaintext_history = false\n\
                 [history.origin]\nurl = {:?}\nbranch = {:?}\n",
                history.origin, BRANCH,
            ),
        )
        .unwrap();
        history
    }

    fn configure(&self, encrypted: Option<bool>, host_scoped: bool) {
        let mut config = format!(
            "[vars]\ndots_profiles = \"laptop\"\ndots_state_repo = {:?}\n\
             [settings.age]\nidentity_files = [\"~/throwaway-age-key\"]\n\
             [history.encryption]\nrecipients = [{:?}]\n",
            self.origin, self.recipient,
        );
        if let Some(encrypted) = encrypted {
            let variant = if host_scoped {
                ", variants = [{ profile = \"host-fixture\" }]"
            } else {
                ""
            };
            config.push_str(&format!(
                "[dotfiles]\n\"~/fixture/payload\" = {{ mode = \"track\", encrypt = {encrypted}{variant} }}\n",
            ));
        }
        fs::write(self.world.root().join("config.toml"), config).unwrap();
    }

    fn isolate(&self, cmd: &mut FixtureCommand<'_>) {
        let base = self.world.base();
        cmd.env("CARGO_HOME", base.join("cargo"))
            .env("RUSTUP_HOME", base.join("rustup"))
            .env("GIT_TEMPLATE_DIR", base.join("git-template"))
            .env("MISE_CONFIG_DIR", self.world.root())
            .env("MISE_TRUSTED_CONFIG_PATHS", self.world.root())
            .env("MISE_AUTO_INSTALL", "0")
            .env("MISE_AUTO_UPDATE", "0")
            .env("MISE_OFFLINE", "1")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_TERMINAL_PROMPT", "0")
            .envs(self.environment.iter().copied())
            .stdin(Stdio::null());
    }

    fn command(&self, program: &str) -> FixtureCommand<'_> {
        let mut cmd = self.world.command(program);
        self.isolate(&mut cmd);
        cmd
    }

    fn dots(&self) -> FixtureCommand<'_> {
        let mut cmd = self.world.dots();
        self.isolate(&mut cmd);
        cmd
    }

    fn observed_backup(&self) -> (FixtureCommand<'_>, PathBuf) {
        let base = self.world.root().parent().unwrap();
        let bin = base.join("observe-git");
        fs::create_dir(&bin).unwrap();
        let git = bin.join("git");
        fs::write(
            &git,
            r#"#!/bin/sh
case " $* " in
    *" ls-remote "*" --get-url "*) ;;
    *" ls-remote "*) printf 'ls-remote\n' >> "$FIXTURE_GIT_LOG" ;;
    *" fetch "*) printf 'fetch\n' >> "$FIXTURE_GIT_LOG" ;;
    *" push "*) printf 'push\n' >> "$FIXTURE_GIT_LOG" ;;
esac
exec "$FIXTURE_REAL_GIT" "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
        let real_git = text(ok(self.command("sh").args(["-c", "command -v git"])));
        let original_path = std::env::var_os("PATH").unwrap();
        let path =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&original_path)))
                .unwrap();
        let log = base.join("git-observations");
        let mut cmd = self.dots();
        cmd.arg("backup")
            .env("PATH", path)
            .env("FIXTURE_REAL_GIT", real_git)
            .env("FIXTURE_GIT_LOG", &log);
        (cmd, log)
    }

    fn git(&self, repo: &Path) -> FixtureCommand<'_> {
        let mut cmd = self.world.git();
        self.isolate(&mut cmd);
        cmd.arg("--git-dir").arg(repo);
        cmd
    }

    fn mise(&self, operation: &str) -> FixtureCommand<'_> {
        let mut cmd = self.command("mise");
        cmd.args([
            "-E",
            "laptop,host-fixture",
            "bootstrap",
            "dotfiles",
            operation,
        ]);
        cmd
    }

    fn save(&self) -> String {
        ok(self.mise("save").env("GIT_ALLOW_PROTOCOL", ""));
        self.tip(&self.store, "refs/heads/main")
    }

    fn tip(&self, repo: &Path, name: &str) -> String {
        text(ok(self.git(repo).args(["rev-parse", "--verify", name])))
    }

    fn object(&self, repo: &Path, checkpoint: &str, path: &str) -> Vec<u8> {
        ok(self
            .git(repo)
            .args(["show", &format!("{checkpoint}:{path}")]))
        .stdout
    }

    fn preflight(&self) -> Result<(), Fail> {
        publication::preflight(
            |args, access| self.probe(args, access),
            |args| self.converse(args),
            BRANCH,
            &self.origin,
            &self.tip(&self.store, "refs/heads/main"),
            false,
        )
        .map(|_| ())
    }

    fn probe(&self, args: &[&str], access: GitAccess<'_>) -> Result<Output, Fail> {
        let mut cmd = self.git(&self.store);
        if let Some(parameters) = git_parameters(access, cmd.get_envs()) {
            cmd.env("GIT_CONFIG_PARAMETERS", parameters);
        }
        cmd.envs(git_environment(access))
            .args(args)
            .output()
            .map_err(|_| Fail::new(1, "fixture Git did not run"))
    }

    fn converse(&self, args: &[&str]) -> Result<FixtureConversation, Fail> {
        self.git(&self.store)
            .envs(git_environment(GitAccess::Local))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map(FixtureConversation)
            .map_err(|_| Fail::new(1, "fixture Git did not run"))
    }

    fn empty_remote(&self, absent: &str) {
        assert!(
            ok(self.git(&self.remote).arg("for-each-ref"))
                .stdout
                .is_empty()
        );
        assert!(
            !self
                .git(&self.remote)
                .args(["cat-file", "-e", absent])
                .output()
                .unwrap()
                .status
                .success()
        );
    }

    fn assert_refusal(&self, old: &str, path: &str) {
        let refs = ok(self.git(&self.store).arg("for-each-ref")).stdout;
        let before = ok(self.git(&self.store).args(["count-objects", "-v"])).stdout;
        let refusal = self.preflight().unwrap_err();
        assert_ne!(refusal.status, 0);
        assert!(
            refusal.diagnostic.contains(path) && refusal.diagnostic.contains(old),
            "{refusal}"
        );
        assert!(refusal.diagnostic.contains("separate MISE_STATE_DIR"));
        assert!(!refusal.diagnostic.contains(PAYLOAD.trim()));
        assert_eq!(refs, ok(self.git(&self.store).arg("for-each-ref")).stdout);
        assert_eq!(
            before,
            ok(self.git(&self.store).args(["count-objects", "-v"])).stdout
        );
        self.empty_remote(old);
    }
}

struct FixtureConversation(Child);

impl io::Read for FixtureConversation {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.stdout.as_mut().unwrap().read(bytes)
    }
}

impl io::Write for FixtureConversation {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.stdin.as_mut().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl publication::Conversation for FixtureConversation {
    fn finish(mut self) -> io::Result<bool> {
        drop(self.0.stdin.take());
        Ok(self.read(&mut [0])? == 0 && self.0.wait()?.success())
    }
}

impl Drop for FixtureConversation {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn ok(cmd: &mut FixtureCommand<'_>) -> Output {
    let result = cmd.output().unwrap();
    assert!(result.status.success(), "{result:?}");
    result
}

fn text(output: Output) -> String {
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

#[test]
fn new_clean_delta_leaves_publication_to_native_sync() {
    let history = History::new();
    history.configure(Some(true), true);
    let local = history.save();
    assert!(
        history
            .object(&history.store, &local, HOST_SCOPED)
            .starts_with(b"mise-encrypted-file-v1\n")
    );
    history.preflight().unwrap();
    history.empty_remote(&local);
    ok(history.dots().arg("backup"));
    assert_eq!(history.tip(&history.remote, REMOTE_REF), local);
    let status: serde_json::Value =
        serde_json::from_slice(&ok(history.mise("status").arg("--json")).stdout).unwrap();
    assert!(status["history"]["sync"]["last_publish"].is_string());
}

#[test]
fn new_removed_declaration_does_not_hide_the_old_payload() {
    let history = History::new();
    history.configure(Some(false), true);
    let old = history.save();
    history.configure(None, false);
    let tip = history.save();
    assert_ne!(tip, old);
    assert_eq!(
        history.object(&history.store, &old, HOST_SCOPED),
        PAYLOAD.as_bytes()
    );
    history.assert_refusal(&old, HOST_SCOPED);
}

#[test]
fn new_encryption_in_the_same_slot_does_not_hide_the_old_payload() {
    let history = History::new();
    history.configure(Some(false), true);
    let old = history.save();
    history.configure(Some(true), true);
    let tip = history.save();
    assert!(
        history
            .object(&history.store, &tip, HOST_SCOPED)
            .starts_with(b"mise-encrypted-file-v1\n")
    );
    history.assert_refusal(&old, HOST_SCOPED);
}

#[test]
fn new_host_variant_does_not_hide_the_old_unscoped_payload() {
    let history = History::new();
    history.configure(Some(false), false);
    let old = history.save();
    history.configure(Some(true), true);
    let tip = history.save();
    assert!(
        history
            .object(&history.store, &tip, HOST_SCOPED)
            .starts_with(b"mise-encrypted-file-v1\n")
    );
    assert_eq!(
        history.object(&history.store, &old, UNSCOPED),
        PAYLOAD.as_bytes()
    );
    history.assert_refusal(&old, UNSCOPED);
}

#[test]
fn new_already_on_target_is_excluded_but_native_encryption_audit_still_refuses() {
    let history = History::new();
    history.configure(Some(false), true);
    let old = history.save();
    // This commits the synthetic legacy payload to the disposable destination.
    ok(history
        .git(&history.store)
        .args(["push", &history.origin, &format!("{old}:{REMOTE_REF}")]));
    history.configure(Some(true), true);
    let tip = history.save();
    history.preflight().unwrap();
    assert_eq!(history.tip(&history.remote, REMOTE_REF), old);
    let native = history.mise("sync").output().unwrap();
    assert!(!native.status.success());
    assert!(String::from_utf8_lossy(&native.stderr).contains("unencrypted or invalid version"));
    assert_eq!(history.tip(&history.remote, REMOTE_REF), old);
    assert!(
        !history
            .git(&history.remote)
            .args(["cat-file", "-e", &tip])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn new_plaintext_on_a_different_remote_ref_is_new_to_the_target_branch() {
    let history = History::new();
    history.configure(Some(false), false);
    let old = history.save();
    ok(history.git(&history.store).args([
        "push",
        &history.origin,
        &format!("{old}:refs/heads/other-host"),
    ]));
    history.configure(None, false);
    history.save();
    let refusal = history.preflight().unwrap_err();
    assert!(refusal.diagnostic.contains(UNSCOPED) && refusal.diagnostic.contains(&old));
    assert_eq!(history.tip(&history.remote, "refs/heads/other-host"), old);
    assert!(
        !history
            .git(&history.remote)
            .args(["rev-parse", "--verify", REMOTE_REF])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn new_magic_prefix_does_not_make_a_plaintext_blob_an_envelope() {
    let history = History::new();
    let live = history.world.home().join("fixture/payload");
    fs::write(live, format!("mise-encrypted-file-v1\n{PAYLOAD}")).unwrap();
    history.configure(Some(false), true);
    let old = history.save();
    history.configure(None, false);
    history.save();
    history.assert_refusal(&old, HOST_SCOPED);
}

const SCRYPT_SALT: &str = "AAAAAAAAAAAAAAAAAAAAAA";

fn synthetic_age(stanzas: &str) -> Vec<u8> {
    let mac = "A".repeat(43);
    let mut age = format!("age-encryption.org/v1\n{stanzas}--- {mac}\n").into_bytes();
    age.extend([0; 33]);
    age
}

#[test]
fn new_scrypt_requires_canonical_fields_and_a_sole_stanza() {
    let body = "A".repeat(43);
    let valid = format!("-> scrypt {SCRYPT_SALT} 18\n{body}\n");
    let plugin = "-> plugin-fixture arbitrary\n\n";
    assert!(publication::age_file(&synthetic_age(&valid)));
    assert!(publication::age_file(&synthetic_age(plugin)));
    for malformed in [
        "-> scrypt\n\n".to_owned(),
        format!("-> scrypt {SCRYPT_SALT}\n{body}\n"),
        format!("-> scrypt {SCRYPT_SALT} 18 extra\n{body}\n"),
        format!("-> scrypt {} 18\n{body}\n", &SCRYPT_SALT[..21]),
        format!("-> scrypt {}B 18\n{body}\n", &SCRYPT_SALT[..21]),
        format!("-> scrypt {SCRYPT_SALT} 18\n\n"),
        format!("-> scrypt {SCRYPT_SALT} 18\n{}\n", &body[..42]),
        format!("-> scrypt {SCRYPT_SALT} 18\n{body}A\n"),
        format!("-> scrypt {SCRYPT_SALT} 18\n{}B\n", &body[..42]),
        format!("{plugin}{valid}"),
        format!("{valid}{plugin}"),
        format!("{valid}{valid}"),
    ] {
        assert!(
            !publication::age_file(&synthetic_age(&malformed)),
            "{malformed:?}"
        );
    }
    for factor in ["0", "018", "+18", "-18", "1e8"] {
        let malformed = format!("-> scrypt {SCRYPT_SALT} {factor}\n{body}\n");
        assert!(
            !publication::age_file(&synthetic_age(&malformed)),
            "{factor}"
        );
    }
}

#[test]
fn new_backup_rejects_malformed_scrypt_history_before_native_sync() {
    let history = History::new();
    history.configure(Some(false), true);
    let live = history.world.home().join("fixture/payload");
    let save_envelope = |stanzas: &str| {
        let age = synthetic_age(stanzas);
        let mut wrapper = b"mise-encrypted-file-v1\n\x84\xa4path\xd9".to_vec();
        wrapper.push(u8::try_from(HOST_SCOPED.len()).unwrap());
        wrapper.extend_from_slice(HOST_SCOPED.as_bytes());
        wrapper.extend_from_slice(b"\xa4mode\xa6100644\xa6scheme\xd9\x40");
        wrapper.extend([b'0'; 64]);
        wrapper.extend_from_slice(b"\xaaciphertext\xc4");
        wrapper.push(u8::try_from(age.len()).unwrap());
        wrapper.extend(age);
        fs::write(&live, &wrapper).unwrap();
        let checkpoint = history.save();
        assert_eq!(
            history.object(&history.store, &checkpoint, HOST_SCOPED),
            wrapper
        );
        checkpoint
    };
    let body = "A".repeat(43);
    let valid = save_envelope(&format!("-> scrypt {SCRYPT_SALT} 18\n{body}\n"));
    history.preflight().unwrap();
    let malformed = save_envelope("-> scrypt\n\n");
    assert_ne!(malformed, valid);
    history.configure(None, false);
    let tip = history.save();

    let real_mise = text(ok(history.command("sh").args(["-c", "command -v mise"])));
    let wrapper = history.world.base().join("observe-mise");
    let sync_log = history.world.base().join("native-sync");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
case " $* " in
    *" bootstrap dotfiles sync "*) : > "$FIXTURE_SYNC_LOG"; exit 97 ;;
esac
exec "$FIXTURE_REAL_MISE" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let (mut backup, trace) = history.observed_backup();
    let output = backup
        .env("DOTS_MISE_BIN", &wrapper)
        .env("FIXTURE_REAL_MISE", real_mise)
        .env("FIXTURE_SYNC_LOG", &sync_log)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    let expected = format!(
        "plaintext or invalid encrypted payload at {HOST_SCOPED:?} in checkpoint {malformed}"
    );
    assert!(diagnostic.contains(&expected), "{diagnostic}");
    assert!(!sync_log.exists());
    let trace = fs::read_to_string(trace).unwrap();
    assert!(!trace.is_empty() && trace.lines().all(|operation| operation == "ls-remote"));
    assert_eq!(history.tip(&history.store, "refs/heads/main"), tip);
    history.empty_remote(&malformed);
}

#[test]
fn new_unscoped_config_track_uses_the_checkpoint_manifest() {
    let history = History::new();
    let live = history.world.root().join("fixture/payload");
    fs::create_dir(live.parent().unwrap()).unwrap();
    fs::write(&live, PAYLOAD).unwrap();
    history.configure(Some(false), false);
    let config = history.world.root().join("config.toml");
    let input = fs::read_to_string(&config)
        .unwrap()
        .replace("\"~/fixture/payload\"", &format!("{:?}", live));
    fs::write(config, input).unwrap();
    let old = history.save();
    assert_eq!(
        history.object(&history.store, &old, "config/fixture/payload"),
        PAYLOAD.as_bytes()
    );
    history.configure(None, false);
    history.save();
    history.assert_refusal(&old, "config/fixture/payload");
}

#[test]
fn new_changed_destination_tip_refuses() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    let other = history.world.root().parent().unwrap().join("second.git");
    ok(history.git(&other).args(["init", "--bare"]));
    let other_origin = format!("file://{}", other.display());
    ok(history
        .git(&history.store)
        .args(["push", &other_origin, &format!("{tip}:{REMOTE_REF}")]));
    let observed = std::cell::Cell::new(false);
    let err = publication::preflight(
        |args, access| {
            if access == GitAccess::Remote && observed.replace(true) {
                let mut changed = args.to_vec();
                changed[4] = &other_origin;
                return history.probe(&changed, access);
            }
            history.probe(args, access)
        },
        |args| history.converse(args),
        BRANCH,
        &history.origin,
        &tip,
        false,
    )
    .unwrap_err();
    assert!(err.diagnostic.contains("changed during verification"));
    history.empty_remote(&tip);
}

#[test]
fn new_backup_default_false_refuses_before_native_sync() {
    let history = History::new();
    history.configure(Some(false), false);
    let old = history.save();
    history.configure(Some(true), true);
    let config = history.world.root().join("config.local.toml");
    let input = fs::read_to_string(&config)
        .unwrap()
        .replace("allow_plaintext_history = false\n", "");
    fs::write(config, input).unwrap();
    let tip = history.save();

    let (mut backup, trace) = history.observed_backup();
    let refused = backup.output().unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        diagnostic.contains(UNSCOPED) && diagnostic.contains(&old),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("separate MISE_STATE_DIR"));
    assert!(!diagnostic.contains(PAYLOAD.trim()));
    let git_trace = fs::read_to_string(trace).unwrap();
    assert!(git_trace.contains("ls-remote"));
    assert!(!git_trace.contains("push") && !git_trace.contains("fetch"));
    assert_eq!(history.tip(&history.store, "refs/heads/main"), tip);
    history.empty_remote(&old);
}

#[test]
fn new_backup_explicit_effective_opt_in_leaves_publication_to_native_sync() {
    let history = History::new();
    history.configure(Some(false), false);
    let old = history.save();
    history.configure(Some(true), true);
    // Prepare the encrypted tip with native mise so this test reaches the
    // publication policy after the independent capture guard.
    history.save();

    let refused = history.dots().arg("backup").output().unwrap();
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let diagnostic = String::from_utf8(refused.stderr).unwrap();
    assert!(diagnostic.contains(UNSCOPED) && diagnostic.contains(&old));
    history.empty_remote(&old);
    ok(history
        .dots()
        .arg("backup")
        .env("MISE_HISTORY_ALLOW_PLAINTEXT_HISTORY", "true"));
    let published = history.tip(&history.remote, REMOTE_REF);
    assert_eq!(
        history.object(&history.remote, &old, UNSCOPED),
        PAYLOAD.as_bytes()
    );
    ok(history
        .git(&history.remote)
        .args(["merge-base", "--is-ancestor", &old, &published]));
    let status: serde_json::Value =
        serde_json::from_slice(&ok(history.mise("status").arg("--json")).stdout).unwrap();
    assert!(status["history"]["sync"]["last_publish"].is_string());
}

#[test]
fn new_allow_plaintext_requires_a_successful_exact_boolean() {
    use std::os::unix::process::ExitStatusExt as _;
    let output = |raw, stdout: &[u8]| Output {
        status: std::process::ExitStatus::from_raw(raw),
        stdout: stdout.to_vec(),
        stderr: b"private configuration diagnostic".to_vec(),
    };
    for (raw, bytes) in [
        (0, b"".as_slice()),
        (0, b"TRUE\n"),
        (0, b"true\nfalse\n"),
        (256, b"true\n"),
    ] {
        let error = publication::allows_plaintext(output(raw, bytes)).unwrap_err();
        assert_ne!(error.status, 0);
        assert!(error.diagnostic.contains("history.allow_plaintext_history"));
        assert!(
            error
                .diagnostic
                .contains("dots mise settings get history.allow_plaintext_history")
        );
        assert!(
            !error
                .diagnostic
                .contains("private configuration diagnostic")
        );
    }
    assert!(publication::allows_plaintext(output(0, b"true\n")).unwrap());
    assert!(!publication::allows_plaintext(output(0, b"false\n")).unwrap());
}

#[test]
fn new_recovery_can_publish_from_separate_state_without_rewriting_history() {
    let history = History::new();
    history.configure(Some(false), false);
    let old = history.save();
    history.configure(Some(true), true);
    let tip = history.save();
    history.assert_refusal(&old, UNSCOPED);

    let base = history.world.root().parent().unwrap();
    let clean_config = base.join("fresh-config");
    let clean_state = base.join("fresh-state");
    let clean_remote = base.join("fresh-origin.git");
    let clean_origin = format!("file://{}", clean_remote.display());
    fs::create_dir(&clean_config).unwrap();
    fs::create_dir(&clean_state).unwrap();
    ok(history.git(&clean_remote).args(["init", "--bare"]));
    for name in ["config.toml", "config.local.toml"] {
        let source = fs::read_to_string(history.world.root().join(name)).unwrap();
        fs::write(
            clean_config.join(name),
            source.replace(&history.origin, &clean_origin),
        )
        .unwrap();
    }
    ok(history
        .dots()
        .arg("backup")
        .current_dir(&clean_config)
        .env("DOTS_ROOT", &clean_config)
        .env("MISE_CONFIG_DIR", &clean_config)
        .env("MISE_TRUSTED_CONFIG_PATHS", &clean_config)
        .env("MISE_STATE_DIR", &clean_state));
    let published = history.tip(&clean_remote, REMOTE_REF);
    assert!(
        history
            .object(&clean_remote, &published, HOST_SCOPED)
            .starts_with(b"mise-encrypted-file-v1\n")
    );
    assert!(
        !history
            .git(&clean_remote)
            .args(["cat-file", "-e", &old])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(history.tip(&history.store, "refs/heads/main"), tip);
    assert_eq!(
        history.object(&history.store, &old, UNSCOPED),
        PAYLOAD.as_bytes()
    );
    history.empty_remote(&old);
}

#[test]
fn new_backup_refusal_names_escaped_path_and_checkpoint() {
    let history = History::new();
    let source = history.world.home().join("fixture/payload");
    let quoted_path = "fixture/payload\"quoted";
    fs::rename(source, history.world.home().join(quoted_path)).unwrap();
    history.configure(Some(false), false);
    let config = history.world.root().join("config.toml");
    let updated = fs::read_to_string(&config).unwrap().replace(
        "\"~/fixture/payload\"",
        &format!("{:?}", format!("~/{quoted_path}")),
    );
    fs::write(config, updated).unwrap();
    let old = history.save();
    history.configure(None, false);
    let refused = history.dots().arg("backup").output().unwrap();
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8(refused.stderr).unwrap();
    let escaped = format!("home/{quoted_path}");
    let expected =
        format!("plaintext or invalid encrypted payload at {escaped:?} in checkpoint {old}.");
    let line = stderr
        .lines()
        .find(|line| line.contains(&expected))
        .unwrap_or_else(|| panic!("{stderr}"));
    assert!(line.contains("run dots backup with a separate MISE_STATE_DIR."));
    println!("{line}");
    history.empty_remote(&old);
}

#[test]
fn new_current_unencrypted_declaration_stops_before_preflight() {
    let history = History::new();
    history.configure(Some(false), true);
    let old = history.save();
    let (mut backup, trace) = history.observed_backup();
    let refused = backup.output().unwrap();
    assert_eq!(refused.status.code(), Some(2));
    let trace = fs::read_to_string(trace).unwrap_or_else(|error| {
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        String::new()
    });
    assert!(
        trace.is_empty(),
        "unexpected Git network commands {trace:?}"
    );
    assert_eq!(history.tip(&history.store, "refs/heads/main"), old);
    history.empty_remote(&old);
}

#[test]
fn new_split_routes_refuse_before_any_remote_contact() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    let origin = "https://github.com/example/fixture.git";
    let other = "ssh://git@github.com/example/fixture.git";
    let error = publication::preflight(
        |args, access| {
            assert!(access == GitAccess::Local);
            history
                .git(&history.store)
                .envs(git_environment(access))
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", format!("url.{other}.pushInsteadOf"))
                .env("GIT_CONFIG_VALUE_0", origin)
                .args(args)
                .output()
                .map_err(|_| Fail::new(1, "fixture Git did not run"))
        },
        |args| history.converse(args),
        BRANCH,
        origin,
        &tip,
        false,
    )
    .unwrap_err();
    assert!(error.diagnostic.contains("different fetch and push routes"));
}

#[test]
fn new_only_ref_queries_allow_git_transport_and_do_not_prompt() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    let ref_queries = std::cell::Cell::new(0);
    publication::preflight(
        |args, access| {
            // This checkpoint has only a host-scoped payload.
            assert!(!args.contains(&"--parents"));
            let mut cmd = history.git(&history.store);
            cmd.env("GIT_TERMINAL_PROMPT", "1")
                .envs(git_environment(access))
                .args(args);
            let env = |name| {
                cmd.get_envs()
                    .find_map(|(key, value)| (key == name).then_some(value))
                    .flatten()
            };
            if args.first() == Some(&"ls-remote") {
                assert_eq!(env("GIT_TERMINAL_PROMPT").unwrap(), "0");
                assert_eq!(env("GIT_ALLOW_PROTOCOL").unwrap(), "file");
                ref_queries.set(ref_queries.get() + 1);
            } else {
                assert_eq!(env("GIT_ALLOW_PROTOCOL").unwrap(), "");
            }
            cmd.output()
                .map_err(|_| Fail::new(1, "fixture Git did not run"))
        },
        |args| history.converse(args),
        BRANCH,
        &history.origin,
        &tip,
        false,
    )
    .unwrap();
    assert_eq!(ref_queries.get(), 2);
    history.empty_remote(&tip);
}

fn with_unscoped_config(history: &History) {
    let live = history.world.root().join("fixture/payload");
    fs::create_dir(live.parent().unwrap()).unwrap();
    fs::write(&live, PAYLOAD).unwrap();
    history.configure(Some(false), false);
    let config = history.world.root().join("config.toml");
    let input = fs::read_to_string(&config)
        .unwrap()
        .replace("\"~/fixture/payload\"", &format!("{live:?}"));
    fs::write(config, input).unwrap();
}

fn replace_manifest(history: &History, original: &str, donor: &str, parents: &[&str]) -> String {
    let index = history
        .world
        .root()
        .parent()
        .unwrap()
        .join("fixture-tree-index");
    let git = || {
        let mut cmd = history.git(&history.store);
        cmd.env("GIT_INDEX_FILE", &index);
        cmd
    };
    let manifest = ".mise-history/manifest.json";
    let oid = history.tip(&history.store, &format!("{donor}:{manifest}"));
    ok(git().args(["read-tree", original]));
    ok(git().args(["update-index", "--cacheinfo", "100644", &oid, manifest]));
    // Put ordinary configuration before the potentially tracked payload.
    ok(git().args([
        "update-index",
        "--add",
        "--cacheinfo",
        "100644",
        &oid,
        "config/extra.json",
    ]));
    let tree = text(ok(git().arg("write-tree")));
    let mut commit = git();
    commit.args([
        "commit-tree",
        &tree,
        "-m",
        "synthetic carried unscoped config",
    ]);
    for parent in parents {
        commit.args(["-p", parent]);
    }
    text(ok(&mut commit))
}

#[test]
fn new_unscoped_config_retains_tracked_provenance_from_a_published_merge_parent() {
    let history = History::new();
    with_unscoped_config(&history);
    let old = history.save();
    let path = "config/fixture/payload";
    assert_eq!(
        history.object(&history.store, &old, path),
        PAYLOAD.as_bytes()
    );
    ok(history
        .git(&history.store)
        .args(["push", &history.origin, &format!("{old}:{REMOTE_REF}")]));
    history.configure(None, false);
    let removed = history.save();
    let independent = replace_manifest(&history, &removed, &removed, &[]);
    let merge = replace_manifest(&history, &old, &removed, &[&independent, &old]);
    ok(history
        .git(&history.store)
        .args(["update-ref", "refs/heads/main", &merge, &removed]));
    let walks = std::cell::RefCell::new(Vec::new());
    let refusal = publication::preflight(
        |args, access| {
            if let ["rev-list", "--timestamp", "--parents", id, "--"] = args {
                walks.borrow_mut().push(id.to_string());
            }
            history.probe(args, access)
        },
        |args| history.converse(args),
        BRANCH,
        &history.origin,
        &merge,
        false,
    )
    .unwrap_err();
    assert!(
        refusal.diagnostic.contains(&format!(
            "plaintext or invalid encrypted payload at {path:?} in checkpoint {merge}"
        )),
        "{refusal}"
    );
    assert_eq!(walks.into_inner(), [merge]);
    assert_eq!(history.tip(&history.remote, REMOTE_REF), old);
}

#[test]
fn new_plain_unscoped_config_without_tracked_provenance_is_allowed() {
    let history = History::new();
    with_unscoped_config(&history);
    let old = history.save();
    history.configure(None, false);
    let plain = history.save();
    // The same file content in a new history with an ordinary configuration
    // tree and no enrollment ancestry is valid native plaintext.
    let checkpoint = replace_manifest(&history, &old, &plain, &[]);
    ok(history
        .git(&history.store)
        .args(["update-ref", "refs/heads/main", &checkpoint, &plain]));
    history.preflight().unwrap();
    let refusal = publication::preflight(
        |args, access| {
            let mut output = history.probe(args, access)?;
            if args.contains(&"--parents") {
                output.stdout.extend_from_slice(b"bad-ancestor\n");
            }
            Ok(output)
        },
        |args| history.converse(args),
        BRANCH,
        &history.origin,
        &checkpoint,
        false,
    )
    .unwrap_err();
    assert!(refusal.diagnostic.contains(&format!(
        "cannot verify history path \"config/extra.json\" in checkpoint {checkpoint}"
    )));
    history.empty_remote(&checkpoint);
}

#[test]
fn new_unreadable_promisor_payload_refuses_without_fetching_it() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    let oid = history.tip(&history.store, &format!("{tip}:{HOST_SCOPED}"));
    let promisor = history.world.root().parent().unwrap().join("promisor.git");
    ok(history.git(&promisor).args(["init", "--bare"]));
    let promised_url = format!("file://{}", promisor.display());
    ok(history
        .git(&history.store)
        .args(["push", &promised_url, &format!("{tip}:{REMOTE_REF}")]));
    ok(history
        .git(&history.store)
        .args(["config", "remote.promise.url", &promised_url]));
    ok(history
        .git(&history.store)
        .args(["config", "remote.promise.promisor", "true"]));
    let (directory, object) = oid.split_at(2);
    fs::remove_file(history.store.join("objects").join(directory).join(object)).unwrap();
    history.assert_refusal(&tip, HOST_SCOPED);
    assert!(
        !history
            .git(&history.store)
            .args(["cat-file", "-e", &oid])
            .env("GIT_ALLOW_PROTOCOL", "")
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn new_per_origin_git_service_override_is_ambiguous() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    for key in ["receivepack", "vcs"] {
        let refusal = publication::preflight(
            |args, access| {
                assert!(access == GitAccess::Local);
                history
                    .git(&history.store)
                    .envs(git_environment(access))
                    .env("GIT_CONFIG_COUNT", "1")
                    .env(
                        "GIT_CONFIG_KEY_0",
                        format!("remote.{}.{key}", history.origin),
                    )
                    .env("GIT_CONFIG_VALUE_0", "synthetic-custom-backend")
                    .args(args)
                    .output()
                    .map_err(|_| Fail::new(1, "fixture Git did not run"))
            },
            |args| history.converse(args),
            BRANCH,
            &history.origin,
            &tip,
            false,
        )
        .unwrap_err();
        assert!(
            refusal
                .diagnostic
                .contains("different fetch and push routes")
        );
    }
    history.empty_remote(&tip);
}

#[test]
fn new_x25519_requires_canonical_share_and_wrapped_key() {
    let valid = "A".repeat(43);
    let noncanonical = format!("{}B", "A".repeat(42));
    let age = |args: &str, body: &str| {
        let mut bytes =
            format!("age-encryption.org/v1\n-> {args}\n{body}\n--- {valid}\n").into_bytes();
        bytes.extend([0; 33]);
        bytes
    };
    assert!(publication::age_file(&age(
        &format!("X25519 {valid}"),
        &valid
    )));
    for (args, body) in [
        ("X25519".to_owned(), valid.as_str()),
        (format!("X25519 {valid} extra"), valid.as_str()),
        (format!("X25519 {noncanonical}"), valid.as_str()),
        (format!("X25519 {}", "A".repeat(42)), valid.as_str()),
        (format!("X25519 {valid}"), ""),
        (format!("X25519 {valid}"), &valid[..42]),
        (format!("X25519 {valid}"), noncanonical.as_str()),
    ] {
        assert!(!publication::age_file(&age(&args, body)));
    }
    assert!(publication::age_file(&age(
        "plugin-fixture arbitrary arguments",
        ""
    )));
    assert!(publication::age_file(&age(
        "fixture-grease arbitrary",
        &format!("{}\n{valid}", "A".repeat(64))
    )));
}

#[test]
fn new_http_exact_scope_disables_redirects_without_changing_other_git_config() {
    let history = History::new();
    let url = "https://fixture.invalid/repo=fixture'with-quote.git/";
    let prior =
        std::ffi::OsStr::new("'http.followRedirects'='true' 'credential.helper'='fixture-helper'");
    // Build the native command without starting it. Real Git in the
    // guarded fixture reads the exact parameters that native sync inherits.
    let mut native = std::process::Command::new("mise");
    native.env_clear().env("GIT_CONFIG_PARAMETERS", prior);
    publication::constrain_http(&mut native, Some(&HttpPolicy::Exact(url.to_owned())));
    let parameters = native
        .get_envs()
        .find_map(|(key, value)| (key == "GIT_CONFIG_PARAMETERS").then_some(value).flatten())
        .unwrap();
    let value = |key: &str, target: &str| {
        text(ok(history
            .git(&history.remote)
            .env("GIT_CONFIG_PARAMETERS", parameters)
            .args(["config", "--get-urlmatch", key, target])))
    };
    assert_eq!(value("http.followRedirects", url), "false");
    assert_eq!(
        value("http.followRedirects", "https://elsewhere.invalid/other"),
        "true"
    );
    assert_eq!(value("credential.helper", url), "fixture-helper");
}

#[test]
fn new_http_slash_scoped_redirect_cannot_supply_remote_ancestry() {
    let history = History::new();
    history.configure(Some(false), false);
    let tip = history.save();
    let requests = http_requests(&tip, |http| {
        let origin = format!("{http}/declared");
        let scoped = format!("{origin}/");
        let competing = format!("http.{scoped}/.followRedirects");
        ok(history
            .git(&history.store)
            .args(["config", &competing, "true"]));

        // The old proof resolved false at the raw URL, but stock Git followed
        // a redirect and returned a checkpoint advertised by a different path.
        let old_params = format!("'http.{origin}.followRedirects'='false'");
        let value = |url: &str| {
            text(ok(history
                .git(&history.store)
                .env("GIT_CONFIG_PARAMETERS", &old_params)
                .args([
                    "config",
                    "--get-urlmatch",
                    "http.followRedirects",
                    url,
                ])))
        };
        assert_eq!(value(&origin), "false");
        assert_eq!(value(&scoped), "true");
        let refs = [
            "ls-remote",
            "--refs",
            "--exit-code",
            "--",
            &origin,
            REMOTE_REF,
        ];
        let lookup = |parameters: &std::ffi::OsStr| {
            history
                .git(&history.store)
                .env("GIT_ALLOW_PROTOCOL", "http")
                .env("GIT_CONFIG_PARAMETERS", parameters)
                .args(refs)
                .output()
                .unwrap()
        };
        let old = lookup(old_params.as_ref());
        assert!(old.status.success());
        assert_eq!(text(old), format!("{tip}\t{REMOTE_REF}"));

        let probe = |args: &[&str], access: GitAccess<'_>| {
            assert!(
                access.is_local(),
                "cleartext HTTP audit queried remote refs"
            );
            history.probe(args, access)
        };
        let refusal = publication::preflight(
            probe,
            |args| history.converse(args),
            BRANCH,
            &origin,
            &tip,
            false,
        )
        .unwrap_err();
        assert_eq!(refusal.status, 1);
        assert!(
            refusal
                .diagnostic
                .contains("plaintext or invalid encrypted payload")
        );

        // A direct route still gets a scoped policy for sync and readback.
        let direct = format!("{http}/direct/");
        assert_eq!(
            publication::http_policy(&probe, &direct).unwrap(),
            Some(HttpPolicy::Exact(direct))
        );
        let mut native = std::process::Command::new("mise");
        native.env_clear();
        publication::constrain_http(&mut native, Some(&HttpPolicy::Exact(scoped)));
        let params = native
            .get_envs()
            .find_map(|(key, value)| (key == "GIT_CONFIG_PARAMETERS").then_some(value).flatten())
            .unwrap();
        assert!(!lookup(params).status.success());
    });
    let advertised_elsewhere = requests
        .iter()
        .filter(|path| path.starts_with("/elsewhere/info/refs"))
        .count();
    assert_eq!(
        advertised_elsewhere, 1,
        "only the old lookup follows a redirect: {requests:?}"
    );
}

fn http_requests(tip: &str, exercise: impl FnOnce(String)) -> Vec<String> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let refs = format!("{tip}\t{REMOTE_REF}\n");
    let (done, stop) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        loop {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if stop.recv_timeout(Duration::from_millis(5))
                        == Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        continue;
                    }
                    return requests;
                }
                Err(err) => panic!("fixture HTTP accept failed: {err}"),
            };
            // An accepted socket can inherit the listener's nonblocking mode.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut lines = BufReader::new(&stream).lines();
            let request = lines.next().unwrap().unwrap();
            let path = request.split_ascii_whitespace().nth(1).unwrap();
            for header in lines {
                if header.unwrap().is_empty() {
                    break;
                }
            }
            requests.push(path.to_owned());
            if let Some(path) = path.strip_prefix("/declared/") {
                write!(stream, "HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: /elsewhere/{path}\r\nContent-Length: 0\r\n\r\n").unwrap();
            } else {
                let body = if path.ends_with("/HEAD") {
                    "ref: refs/heads/host-fixture\n"
                } else {
                    &refs
                };
                write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
        }
    });
    exercise(endpoint);
    drop(done);
    server.join().unwrap()
}

#[test]
fn new_git_askpass_is_suppressed_and_provisioned_helpers_still_work() {
    let history = History::new();
    let file = history.world.base().join("credential-input");
    let sent = history.world.base().join("askpass-ran");
    let askpass = history.world.base().join("askpass");
    let helper = history.world.base().join("credential-helper");
    fs::write(&file, b"protocol=https\nhost=fixture.invalid\n\n").unwrap();
    fs::write(&askpass, "#!/bin/sh\n: > \"$FIXTURE_ASKPASS_LOG\"\n").unwrap();
    fs::write(
        &helper,
        "#!/bin/sh\nprintf 'username=fixture\npassword=synthetic-credential\n'\n",
    )
    .unwrap();
    for program in [&askpass, &helper] {
        fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let run = |helper: Option<&Path>| {
        let mut cmd = history.git(&history.remote);
        cmd.env("GIT_ASKPASS", &askpass)
            .env("SSH_ASKPASS", &askpass)
            .env("FIXTURE_ASKPASS_LOG", &sent)
            .args(["-c", &format!("core.askPass={}", askpass.display())]);
        if let Some(helper) = helper {
            cmd.args(["-c", &format!("credential.helper={}", helper.display())]);
        }
        let params = git_parameters(GitAccess::Remote, cmd.get_envs()).unwrap();
        cmd.envs(git_environment(GitAccess::Remote))
            .env("GIT_CONFIG_PARAMETERS", params)
            .stdin(Stdio::from(fs::File::open(&file).unwrap()))
            .args(["credential", "fill"])
            .output()
            .unwrap()
    };
    assert!(!run(None).status.success());
    assert!(!sent.exists());
    let authenticated = run(Some(&helper));
    assert!(authenticated.status.success());
    assert!(!sent.exists());
}

#[test]
fn new_stock_ssh_guard_uses_batch_mode_with_existing_agent() {
    let history = History::new();
    let mut cmd = history.git(&history.remote);
    let provisioned = history.world.base().join("fixture-agent");
    cmd.env("SSH_AUTH_SOCK", &provisioned);
    assert!(!publication::has_ssh_launcher(|name| fixture_env(
        &cmd, name
    )));
    cmd.envs(git_environment(GitAccess::Ssh));
    assert_eq!(
        fixture_env(&cmd, "GIT_SSH_COMMAND").unwrap(),
        "ssh -oBatchMode=yes"
    );
    assert_eq!(fixture_env(&cmd, "SSH_ASKPASS_REQUIRE").unwrap(), "never");
    assert_eq!(
        fixture_env(&cmd, "SSH_AUTH_SOCK").unwrap(),
        provisioned.as_os_str()
    );
}

fn fixture_env<'a>(cmd: &'a FixtureCommand<'_>, name: &str) -> Option<&'a std::ffi::OsStr> {
    cmd.get_envs()
        .find_map(|(key, value)| (key == name).then_some(value))
        .flatten()
}

#[test]
fn new_configured_ssh_audits_full_local_ancestry_without_probing_the_wrapper() {
    let history = History::new();
    let origin = "ssh://git@fixture.invalid/state.git";
    history.configure(Some(false), false);
    let old = history.save();
    history.configure(None, false);
    let tip = history.save();

    // Model both environment and effective Git config without invoking SSH.
    for command in [
        "ssh -i '/fixture/private identity'",
        "ssh -F /fixture/ssh_config",
        "opaque-launcher",
    ] {
        for from_env in [true, false] {
            let mut launch = history.git(&history.store);
            if from_env {
                launch.env("GIT_SSH_COMMAND", command);
            }
            let err = publication::preflight(
                |args, access| {
                    assert!(access.is_local());
                    let mut git = history.git(&history.store);
                    if !from_env {
                        git.env("GIT_CONFIG_COUNT", "1")
                            .env("GIT_CONFIG_KEY_0", "core.sshCommand")
                            .env("GIT_CONFIG_VALUE_0", command);
                    }
                    git.envs(git_environment(access))
                        .args(args)
                        .output()
                        .map_err(|_| Fail::new(1, "fixture Git did not run"))
                },
                |args| history.converse(args),
                BRANCH,
                origin,
                &tip,
                publication::has_ssh_launcher(|name| fixture_env(&launch, name)),
            )
            .unwrap_err();
            assert!(err.diagnostic.contains(UNSCOPED) && err.diagnostic.contains(&old));
            assert!(!err.diagnostic.contains(command));
        }
    }
    history.empty_remote(&old);
}

#[test]
fn new_cleartext_http_audits_full_ancestry_without_an_initial_ref_query() {
    let history = History::new();
    history.configure(Some(false), false);
    let tip = history.save();
    let refusal = publication::preflight(
        |args, access| {
            assert!(access.is_local(), "initial audit attempted a remote query");
            history.probe(args, access)
        },
        |args| history.converse(args),
        BRANCH,
        "http://fixture.invalid/state.git",
        &tip,
        false,
    )
    .unwrap_err();
    assert!(refusal.diagnostic.contains(UNSCOPED) && refusal.diagnostic.contains(&tip));
}

#[test]
fn new_unverified_http_scope_audits_full_local_ancestry_before_network() {
    use std::os::unix::process::ExitStatusExt as _;

    let run = |history: &History, tip: &str| {
        publication::preflight(
            |args, access| match access {
                GitAccess::CheckHttp(_) => Ok(Output {
                    status: std::process::ExitStatus::from_raw(128 << 8),
                    stdout: Vec::new(),
                    stderr: b"private Git URL matcher diagnostic".to_vec(),
                }),
                GitAccess::Local => history.probe(args, access),
                _ => panic!("an unverified HTTP route must not supply ref ancestry"),
            },
            |args| history.converse(args),
            BRANCH,
            "http://%31%32%37.0.0.1:9/fixture",
            tip,
            false,
        )
    };
    let history = History::new();
    history.configure(Some(false), false);
    let old = history.save();
    history.configure(None, false);
    let tip = history.save();
    let refusal = run(&history, &tip).unwrap_err();
    assert!(refusal.diagnostic.contains(UNSCOPED) && refusal.diagnostic.contains(&old));
    assert!(
        !refusal
            .diagnostic
            .contains("private Git URL matcher diagnostic")
    );

    let clean = History::new();
    clean.configure(Some(true), true);
    let tip = clean.save();
    assert_eq!(run(&clean, &tip).unwrap(), Some(HttpPolicy::Default));
    clean.empty_remote(&tip);
}

#[test]
fn new_age_ssh_recipient_stanzas_require_the_builtin_fields() {
    let tag = "A".repeat(6);
    let share = "A".repeat(43);
    let rsa = "A".repeat(342);
    let raw = |args: &str, body: &str| {
        let mut bytes = format!("age-encryption.org/v1\n-> {args}\n").into_bytes();
        for line in body.as_bytes().chunks(64) {
            bytes.extend_from_slice(line);
            bytes.push(b'\n');
        }
        if body.len().is_multiple_of(64) {
            bytes.push(b'\n');
        }
        bytes.extend(format!("--- {share}\n").as_bytes());
        bytes.extend([0; 33]);
        bytes
    };
    let ed = format!("ssh-ed25519 {tag} {share}");
    assert!(publication::age_file(&raw(&ed, &share)));
    for (args, body) in [
        ("ssh-ed25519".to_owned(), share.as_str()),
        (format!("ssh-ed25519 {share}"), share.as_str()),
        (format!("ssh-ed25519 AAAAAQ {share} extra"), share.as_str()),
        (format!("ssh-ed25519 AAAAAB {share}"), share.as_str()),
        (
            format!("ssh-ed25519 {tag} {}", &share[..42]),
            share.as_str(),
        ),
        (ed.clone(), ""),
        (ed, &share[..42]),
    ] {
        assert!(!publication::age_file(&raw(&args, body)));
    }

    let rsa_args = format!("ssh-rsa {tag}");
    assert!(publication::age_file(&raw(&rsa_args, &rsa)));
    for (args, body) in [
        ("ssh-rsa".to_owned(), rsa.as_str()),
        (format!("ssh-rsa {tag} extra"), rsa.as_str()),
        ("ssh-rsa AAAAAB".to_owned(), rsa.as_str()),
        (rsa_args, &rsa[..340]),
    ] {
        assert!(!publication::age_file(&raw(&args, body)));
    }
}

/// `dots backup` with BATCH, a shell fragment, in place of the audit's
/// `git cat-file --batch`. Every other Git call is logged with its parent.
fn backup_with_batch<'a>(history: &'a History, batch: &str) -> (FixtureCommand<'a>, PathBuf) {
    let base = history.world.base();
    let bin = base.join("batch-git");
    fs::create_dir_all(&bin).unwrap();
    let git = bin.join("git");
    fs::write(
        &git,
        format!(
            "#!/bin/sh\necho \"$PPID $*\" >> \"$FIXTURE_GIT_LOG\"\n\
             case \" $* \" in *' cat-file --batch '*)\n{batch}\n;; esac\n\
             exec \"$FIXTURE_REAL_GIT\" \"$@\"\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
    let real_git = text(ok(history.command("sh").args(["-c", "command -v git"])));
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let log = base.join("batch-git-log");
    fs::write(&log, "").unwrap();
    let mut cmd = history.dots();
    cmd.arg("backup")
        .env("PATH", path)
        .env("FIXTURE_REAL_GIT", real_git)
        .env("FIXTURE_GIT_LOG", &log)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    (cmd, log)
}

#[test]
fn new_audit_git_processes_do_not_grow_with_checkpoints() {
    let history = History::new();
    history.configure(Some(true), true);
    let mut tip = history.save();
    let processes = || {
        let (mut backup, log) = backup_with_batch(&history, "");
        let backup = backup.spawn().unwrap();
        let parent = format!("{} ", backup.id());
        let output = backup.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        fs::read_to_string(log)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with(&parent))
            .count()
    };
    processes();

    // Each new checkpoint has a payload of its own to audit.
    let live = history.world.home().join("fixture/payload");
    let mut publish = |checkpoints: usize| {
        for _ in 0..checkpoints {
            fs::write(&live, format!("{PAYLOAD}{tip}")).unwrap();
            let next = history.save();
            assert_ne!(next, tip);
            tip = next;
        }
        let count = processes();
        assert_eq!(history.tip(&history.remote, REMOTE_REF), tip);
        count
    };
    assert_eq!(publish(1), publish(6));
}

#[test]
fn new_batch_death_refuses_before_native_sync() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    for (batch, diagnostic) in [
        ("exit 0", "cannot verify history path"),
        // Dies within an object, with a successful status.
        (
            "read -r name; echo \"$name\" | \"$FIXTURE_REAL_GIT\" \"$@\" | head -c 60; exit 0",
            "cannot verify history path",
        ),
        // Dies after it has answered everything.
        (
            "\"$FIXTURE_REAL_GIT\" \"$@\"; exit 1",
            "could not finish reading saved history",
        ),
        (
            "\"$FIXTURE_REAL_GIT\" \"$@\"; echo trailing; exit 0",
            "could not finish reading saved history",
        ),
    ] {
        let (mut backup, log) = backup_with_batch(&history, batch);
        let refused = backup.output().unwrap();
        assert_eq!(refused.status.code(), Some(1), "{batch}: {refused:?}");
        let stderr = String::from_utf8(refused.stderr).unwrap();
        assert!(stderr.contains(diagnostic), "{batch}: {stderr}");
        assert!(stderr.contains("separate MISE_STATE_DIR"));
        let log = fs::read_to_string(log).unwrap();
        assert!(log.contains("cat-file --batch") && !log.contains(" push "));
        history.empty_remote(&tip);
    }
}

#[test]
fn new_interrupt_during_the_audit_stops_its_reader_and_publishes_nothing() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    let ready = history.world.base().join("batch-pid");
    let (mut backup, log) = backup_with_batch(
        &history,
        "trap '' INT TERM; echo $$ > \"$FIXTURE_READY\"; while :; do sleep 1; done",
    );
    let backup = backup.env("FIXTURE_READY", &ready).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let reader = loop {
        if let Ok(pid) = fs::read_to_string(&ready)
            && let Ok(pid) = pid.trim_end().parse::<libc::pid_t>()
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "the audit did not start");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        unsafe { libc::kill(backup.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let output = backup.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    assert_eq!(unsafe { libc::kill(reader, 0) }, -1);
    assert!(!fs::read_to_string(log).unwrap().contains(" push "));
    history.empty_remote(&tip);
}

/// The first conversation gives scripted output, and fails the test if the
/// audit reads on after its end. Any later one is real.
enum Scripted {
    Reply(Box<dyn io::Read>, bool),
    Real(FixtureConversation),
}

impl io::Read for Scripted {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Reply(reply, ends) => {
                let count = reply.read(bytes)?;
                assert!(count != 0 || *ends, "the audit read past a refused header");
                Ok(count)
            }
            Self::Real(real) => real.read(bytes),
        }
    }
}

impl io::Write for Scripted {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Reply(..) => Ok(bytes.len()),
            Self::Real(real) => real.write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl publication::Conversation for Scripted {
    fn finish(self) -> io::Result<bool> {
        match self {
            Self::Reply(..) => Ok(true),
            Self::Real(real) => real.finish(),
        }
    }
}

fn preflight_after(
    history: &History,
    tip: &str,
    reply: impl io::Read + 'static,
    ends: bool,
) -> Result<(), Fail> {
    let first = std::cell::RefCell::new(Some(Scripted::Reply(Box::new(reply), ends)));
    publication::preflight(
        |args, access| history.probe(args, access),
        |args| match first.borrow_mut().take() {
            Some(first) => Ok(first),
            None => history.converse(args).map(Scripted::Real),
        },
        BRANCH,
        &history.origin,
        tip,
        false,
    )
    .map(|_| ())
}

#[test]
fn new_unusable_batch_replies_refuse() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    let oid = "1".repeat(40);
    for (reply, ends) in [
        (format!("{oid} missing\n"), false),
        (format!("{oid} tree -1\n"), false),
        (format!("{oid} tree 1 extra\n"), false),
        (format!("{} tree 1\n", "0".repeat(40)), false),
        ("x".repeat(100_000), false),
        (String::new(), true),
        (format!("{oid} tree 9"), true),
        (format!("{oid} tree 9\n100644 a"), true),
        (format!("{oid} tree 8\n100644 a"), true),
        (format!("{oid} tree 8\n100644 ab"), true),
        (format!("{oid} blob 8\n100644 a"), true),
        // A whole tree without a checkpoint's files.
        (format!("{oid} tree 0\n\n"), true),
    ] {
        let script = io::Cursor::new(reply.clone().into_bytes());
        let refusal = preflight_after(&history, &tip, script, ends).unwrap_err();
        let expected =
            format!("cannot verify history path \"<checkpoint tree>\" in checkpoint {tip}");
        assert!(
            refusal.diagnostic.contains(&expected),
            "{reply:?}: {refusal}"
        );
    }
}

#[test]
fn new_unusual_trees_are_left_to_git() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    let oid = "1".repeat(40);
    let size = 256 * 1024 * 1024 + 1;
    let oversized = io::Cursor::new(format!("{oid} tree {size}\n"))
        .chain(io::repeat(0).take(size))
        .chain(&b"\n"[..]);
    preflight_after(&history, &tip, oversized, false).unwrap();
    let id = "o".repeat(20);
    for reply in [
        format!("{tip}^{{tree}} missing\n"),
        format!("{oid} blob 1\nx\n"),
        format!("{oid} tree 9\n100644 a\0\n"),
        format!("{oid} tree 29\n+00644 a\0{id}\n"),
        format!("{oid} tree 28\n100644 \0{id}\n"),
        format!("{oid} tree 58\n100644 b\0{id}100644 a\0{id}\n"),
    ] {
        let script = io::Cursor::new(reply.clone().into_bytes());
        preflight_after(&history, &tip, script, false)
            .unwrap_or_else(|refusal| panic!("{reply:?}: {refusal}"));
    }
}

/// Replace main with a root checkpoint that has BASE's tree and raw ENTRIES,
/// which Git's own commands would refuse to write.
fn raw_checkpoint(history: &History, base: &str, entries: &[(&str, &str, &str)]) -> String {
    let mut tree =
        ok(history
            .git(&history.store)
            .args(["cat-file", "tree", &format!("{base}^{{tree}}")]))
        .stdout;
    for (mode, name, oid) in entries {
        tree.extend(format!("{mode} {name}\0").as_bytes());
        tree.extend(
            (0..oid.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&oid[at..at + 2], 16).unwrap()),
        );
    }
    let input = history.world.base().join("raw-tree");
    fs::write(&input, tree).unwrap();
    let tree = text(ok(history
        .git(&history.store)
        .args(["hash-object", "-t", "tree", "-w", "--literally", "--stdin"])
        .stdin(Stdio::from(fs::File::open(&input).unwrap()))));
    let checkpoint = text(ok(history.git(&history.store).args([
        "commit-tree",
        &tree,
        "-m",
        "synthetic raw tree",
    ])));
    ok(history
        .git(&history.store)
        .args(["update-ref", "refs/heads/main", &checkpoint]));
    checkpoint
}

fn store_blob(history: &History, data: &[u8]) -> String {
    let input = history.world.base().join("raw-blob");
    fs::write(&input, data).unwrap();
    text(ok(history
        .git(&history.store)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::from(fs::File::open(&input).unwrap()))))
}

#[test]
fn new_malformed_entries_and_wrong_object_types_refuse() {
    let history = History::new();
    history.configure(Some(true), true);
    let base = history.save();
    let tree = history.tip(&history.store, &format!("{base}^{{tree}}"));
    let blob = store_blob(&history, PAYLOAD.as_bytes());
    let absent = "1".repeat(40);
    for (entries, diagnostic) in [
        // Git overlooks that this mode does not fit.
        (
            &[("40000100644", "home", blob.as_str())][..],
            "encrypted payload at \"home\"",
        ),
        (&[("100644", "home", &tree)], "path \"home\""),
        (&[("100644", "home", &absent)], "path \"home\""),
        (&[("160000", "home", &blob)], "path \"home\""),
        (&[("100644", "..", &blob)], "path \"..\""),
        (&[("40000", "home", &blob)], "path \"<checkpoint tree>\""),
        (&[("40000", "home", &absent)], "path \"<checkpoint tree>\""),
        (
            &[("100644", "home/x", &blob)],
            "encrypted payload at \"home/x\"",
        ),
        (
            &[("100644", "home", &blob), ("100644", "home", &blob)],
            "path \"<duplicate tree entry>\"",
        ),
        // Git reads any regular mode as 100644 or 100755.
        (
            &[("100664", "home", &blob)],
            "encrypted payload at \"home\"",
        ),
        (
            &[("100755", "home", &blob)],
            "encrypted payload at \"home\"",
        ),
    ] {
        let checkpoint = raw_checkpoint(&history, &base, entries);
        let refusal = history.preflight().unwrap_err();
        assert!(
            refusal
                .diagnostic
                .contains(&format!("{diagnostic} in checkpoint {checkpoint}")),
            "{entries:?}: {refusal}"
        );
    }
}

#[test]
fn new_format_marker_over_its_size_limit_refuses() {
    let history = History::new();
    history.configure(Some(true), true);
    let base = history.save();
    let index = history.world.base().join("marker-index");
    for (size, accepted) in [(65536, true), (65537, false)] {
        let git = || {
            let mut cmd = history.git(&history.store);
            cmd.env("GIT_INDEX_FILE", &index);
            cmd
        };
        let mut marker = b"format = 1\n#".to_vec();
        marker.resize(size, b'x');
        let oid = store_blob(&history, &marker);
        let path = ".mise-history/format.toml";
        ok(git().args(["read-tree", &base]));
        ok(git().args(["update-index", "--cacheinfo", "100644", &oid, path]));
        let tree = text(ok(git().arg("write-tree")));
        let checkpoint = text(ok(git().args(["commit-tree", &tree, "-m", "marker"])));
        ok(git().args(["update-ref", "refs/heads/main", &checkpoint]));
        let result = history.preflight();
        assert_eq!(result.is_ok(), accepted, "{result:?}");
        if let Err(refusal) = result {
            assert!(refusal.diagnostic.contains(path), "{refusal}");
        }
    }
}

#[test]
fn new_sha256_history_is_audited_through_every_tree() {
    let mut history = History::new();
    history.configure(Some(true), true);
    let source = history.save();
    let sha1 = history.store.clone();
    history.store = history.world.base().join("sha256.git");
    ok(history
        .git(&history.store)
        .args(["init", "--bare", "--object-format=sha256"]));
    let index = history.world.base().join("sha256-index");
    let git = || {
        let mut cmd = history.git(&history.store);
        cmd.env("GIT_INDEX_FILE", &index);
        cmd
    };
    for path in [
        ".mise-history/format.toml",
        ".mise-history/manifest.json",
        HOST_SCOPED,
    ] {
        let oid = store_blob(&history, &history.object(&sha1, &source, path));
        assert_eq!(oid.len(), 64);
        ok(git().args(["update-index", "--add", "--cacheinfo", "100644", &oid, path]));
    }
    let commit = || {
        let tree = text(ok(git().arg("write-tree")));
        let checkpoint = text(ok(git().args(["commit-tree", &tree, "-m", "sha256"])));
        ok(git().args(["update-ref", "refs/heads/main", &checkpoint]));
        checkpoint
    };
    commit();
    history.preflight().unwrap();
    let oid = store_blob(&history, PAYLOAD.as_bytes());
    ok(git().args([
        "update-index",
        "--add",
        "--cacheinfo",
        "100644",
        &oid,
        UNSCOPED,
    ]));
    let plaintext = commit();
    let refusal = history.preflight().unwrap_err();
    assert!(refusal.diagnostic.contains(&format!(
        "plaintext or invalid encrypted payload at {UNSCOPED:?} in checkpoint {plaintext}"
    )));
}

#[test]
fn new_trees_deeper_than_git_would_list_refuse() {
    let history = History::new();
    history.configure(Some(true), true);
    let base = history.save();
    // Plaintext at the bottom shows whether the walk arrived there.
    for (depth, limit, arrives) in [
        (64, None, true),
        (65, None, true),
        (65, Some("65"), true),
        (65, Some("64"), false),
        (2048, None, true),
        (2049, None, false),
        (20_000, Some("30000"), true),
    ] {
        let path = format!("home/{}f", "a/".repeat(depth - 1));
        let input = history.world.base().join("deep-import");
        fs::write(
            &input,
            format!(
                "commit refs/heads/main\ncommitter a <a@fixture.invalid> 1 +0000\ndata 1\nx\n\
                 from {base}\nM 100644 inline {path}\ndata 1\nx\n\n"
            ),
        )
        .unwrap();
        ok(history
            .git(&history.store)
            .args(["-c", "core.maxTreeDepth=30000"])
            .args(["fast-import", "--quiet", "--force"])
            .stdin(Stdio::from(fs::File::open(&input).unwrap())));
        if let Some(limit) = limit {
            ok(history
                .git(&history.store)
                .args(["config", "core.maxTreeDepth", limit]));
        }
        let listed = history
            .git(&history.store)
            .args(["ls-tree", "-r", "refs/heads/main"])
            .output()
            .unwrap();
        assert_eq!(listed.status.success(), arrives, "{depth}");
        let refusal = history.preflight().unwrap_err();
        let expected = if arrives {
            format!("plaintext or invalid encrypted payload at {path:?}")
        } else {
            "cannot verify history path \"<checkpoint tree>\"".to_owned()
        };
        assert!(refusal.diagnostic.starts_with(&expected), "{depth}");
        if limit.is_some() {
            ok(history
                .git(&history.store)
                .args(["config", "--unset", "core.maxTreeDepth"]));
        }
    }
}

/// Delivers junk in the same read as the end of the LAST reply.
struct Trailing {
    inner: FixtureConversation,
    requests: std::rc::Rc<std::cell::Cell<usize>>,
    last: usize,
    tail: Option<io::Cursor<Vec<u8>>>,
}

impl io::Read for Trailing {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.requests.get() < self.last {
            return self.inner.read(bytes);
        }
        if self.tail.is_none() {
            drop(self.inner.0.stdin.take());
            let mut tail = Vec::new();
            self.inner.read_to_end(&mut tail)?;
            tail.extend_from_slice(b"trailing\n");
            assert!(tail.len() < bytes.len());
            self.tail = Some(io::Cursor::new(tail));
        }
        self.tail.as_mut().unwrap().read(bytes)
    }
}

impl io::Write for Trailing {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.requests.set(self.requests.get() + 1);
        self.inner.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl publication::Conversation for Trailing {
    fn finish(self) -> io::Result<bool> {
        self.inner.finish()
    }
}

#[test]
fn new_output_buffered_with_the_last_object_refuses() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    let requests = std::rc::Rc::new(std::cell::Cell::new(0));
    let audit = |last| {
        requests.set(0);
        publication::preflight(
            |args, access| history.probe(args, access),
            |args| {
                Ok(Trailing {
                    inner: history.converse(args)?,
                    requests: requests.clone(),
                    last,
                    tail: None,
                })
            },
            BRANCH,
            &history.origin,
            &tip,
            false,
        )
    };
    audit(usize::MAX).unwrap();
    let refusal = audit(requests.get()).unwrap_err();
    assert!(
        refusal
            .diagnostic
            .contains("could not finish reading saved history"),
        "{refusal}"
    );
}

#[test]
fn new_ancestry_is_visited_in_the_order_of_a_plain_rev_list() {
    let history = History::new();
    let repo = history.world.base().join("graphs.git");
    ok(history.git(&repo).args(["init", "--bare"]));
    let mut state = 1_u64;
    let mut random = |below: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize % below
    };
    for graph in 0..4 {
        let mut import = String::new();
        for commit in 0..24_usize {
            // Few distinct dates give ties, and any may precede its parents'.
            let date = [0, 5, 5, 6, 7, 1000][random(6)];
            import.push_str(&format!(
                "commit refs/heads/g{graph}-{commit}\nmark :{}\n\
                 committer a <a@fixture.invalid> {date} +0000\ndata 1\nx\n",
                commit + 1
            ));
            let mut parents: Vec<usize> = (0..random(4))
                .map(|_| commit.saturating_sub(1 + random(6)) + 1)
                .filter(|&parent| parent <= commit)
                .collect();
            parents.sort_unstable();
            parents.dedup();
            for (index, parent) in parents.iter().enumerate() {
                let verb = if index == 0 { "from" } else { "merge" };
                import.push_str(&format!("{verb} :{parent}\n"));
            }
            import.push('\n');
        }
        let input = history.world.base().join("graph-import");
        fs::write(&input, import).unwrap();
        ok(history
            .git(&repo)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::from(fs::File::open(&input).unwrap())));
        let listing =
            ok(history
                .git(&repo)
                .args(["rev-list", "--timestamp", "--parents", "--all", "--"]))
            .stdout;
        let ancestry = publication::Ancestry::parse(&listing).unwrap();
        for start in 0..ancestry.commits.len() {
            let mut walk = publication::Walk::default();
            walk.reach(&ancestry.commits, start);
            let mut order = Vec::new();
            while let Some(at) = walk.next() {
                order.push(ancestry.commits[at].id.as_str());
                for &parent in &ancestry.commits[at].parents {
                    walk.reach(&ancestry.commits, parent);
                }
            }
            let expected = text(ok(history.git(&repo).args(["rev-list", order[0], "--"])));
            assert_eq!(order, expected.lines().collect::<Vec<_>>(), "graph {graph}");
        }
    }
}

#[test]
fn new_unreadable_published_ancestor_refuses_only_before_a_tracked_one() {
    let history = History::new();
    with_unscoped_config(&history);
    let config = history.world.root().join("config.toml");
    let input = fs::read_to_string(&config).unwrap();
    fs::write(&config, input.replace("encrypt = false", "encrypt = true")).unwrap();
    let path = "config/fixture/payload";
    let saved = history.save();
    assert!(
        history
            .object(&history.store, &saved, path)
            .starts_with(b"mise-encrypted-file-v1\n")
    );
    history.configure(None, false);
    let untracked = history.save();

    let index = history.world.base().join("order-index");
    let git = || {
        let mut cmd = history.git(&history.store);
        cmd.env("GIT_INDEX_FILE", &index);
        cmd
    };
    let commit = |manifest: &str, date: &str, parents: &[&str]| {
        ok(git().args(["read-tree", &saved]));
        ok(git().args([
            "update-index",
            "--cacheinfo",
            "100644",
            manifest,
            ".mise-history/manifest.json",
        ]));
        let tree = text(ok(git().arg("write-tree")));
        let mut cmd = git();
        cmd.env("GIT_COMMITTER_DATE", format!("@{date} +0000"))
            .args(["commit-tree", &tree, "-m", "synthetic order"]);
        for parent in parents {
            cmd.args(["-p", parent]);
        }
        text(ok(&mut cmd))
    };
    let manifest =
        |id: &str| history.tip(&history.store, &format!("{id}:.mise-history/manifest.json"));
    let unreadable = store_blob(&history, b"{}");
    for (date, accepted) in [("100", false), ("10", true)] {
        // The merge reaches the unreadable parent directly, and again through
        // the tracked one. Only its date decides which comes first.
        let malformed = commit(&unreadable, date, &[]);
        let tracked = commit(&manifest(&saved), "50", &[&malformed]);
        let merge = commit(&manifest(&untracked), "200", &[&malformed, &tracked]);
        ok(git().args([
            "push",
            "--force",
            &history.origin,
            &format!("{tracked}:{REMOTE_REF}"),
        ]));
        ok(git().args(["update-ref", "refs/heads/main", &merge]));
        let result = history.preflight();
        assert_eq!(result.is_ok(), accepted, "{date}: {result:?}");
        if let Err(refusal) = result {
            assert!(
                refusal.diagnostic.contains(&format!(
                    "cannot verify history path {path:?} in checkpoint {merge}"
                )),
                "{refusal}"
            );
        }
    }
}

#[test]
fn new_interrupt_typed_at_a_reader_with_the_terminal_keeps_its_status() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    for on_interrupt in ["exit 42", "echo stopped; exit 42"] {
        // Stop within a reply, as a wrapper that prompts would. BusyBox's own
        // `read` polls the terminal first, so it never asks to be foreground.
        let (mut backup, log) = backup_with_batch(
            &history,
            &format!(
                "trap '{on_interrupt}' INT; printf 1111\n\
                 while :; do dd if=/dev/tty bs=1 count=1 >/dev/null 2>&1; done"
            ),
        );
        let (mut master, mut slave) = (-1, -1);
        // openpty initializes both owned descriptors without optional data.
        let (mut terminal, tty) = unsafe {
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ),
                0
            );
            (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave))
        };
        backup
            .stdin(tty.try_clone().unwrap())
            .stdout(tty.try_clone().unwrap())
            .stderr(tty);
        unsafe {
            assert_eq!(libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            assert_eq!(libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK), 0);
            backup.pre_exec(|| {
                if libc::setsid() < 0
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = backup.spawn().unwrap();
        // Only dots and the terminal itself still hold the other end.
        backup
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let group = unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) };
            if group > 0 && group != child.id() as libc::pid_t {
                break;
            }
            if Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
                let _ = child.kill();
                panic!("the reader did not get the terminal: {:?}", child.wait());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        terminal.write_all(b"\x03").unwrap();
        // macOS may never report the end of a terminal whose session is gone.
        let mut output = Vec::new();
        let status = loop {
            let mut bytes = [0; 4096];
            while let Ok(count @ 1..) = terminal.read(&mut bytes) {
                output.extend_from_slice(&bytes[..count]);
            }
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("dots did not stop: {:?}", child.wait());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(
            status.code(),
            Some(42),
            "{on_interrupt}: {}",
            String::from_utf8_lossy(&output)
        );
        assert!(!fs::read_to_string(log).unwrap().contains(" push "));
        history.empty_remote(&tip);
    }
}

/// A published checkpoint that tracks TRACKED, and a later one on main that
/// has no enrollment but holds plaintext at UNTRACKED.
fn formerly_tracked(history: &History, tracked: &str, untracked: &str) -> (String, String) {
    with_unscoped_config(history);
    let saved = history.save();
    history.configure(None, false);
    let removed = history.save();
    let manifest = ".mise-history/manifest.json";
    let enrolled = String::from_utf8(history.object(&history.store, &saved, manifest)).unwrap();
    assert!(enrolled.contains("\"config/fixture/payload\""));
    let enrolled = enrolled.replace("\"config/fixture/payload\"", "\"config/app\"");
    let enrolled = store_blob(history, enrolled.as_bytes());
    let plain = history.tip(&history.store, &format!("{removed}:{manifest}"));
    let payload = store_blob(history, PAYLOAD.as_bytes());
    let index = history.world.base().join("formerly-tracked-index");
    let git = || {
        let mut cmd = history.git(&history.store);
        cmd.env("GIT_INDEX_FILE", &index);
        cmd
    };
    let commit = |manifest_id: &str, path: &str, parents: &[&str]| {
        let input = history.world.base().join("index-info");
        // Git does not normalize paths that it reads from its input.
        fs::write(
            &input,
            format!("100644 {manifest_id}\t{manifest}\n100644 {payload}\t{path}\n"),
        )
        .unwrap();
        ok(git().args(["read-tree", &removed]));
        ok(git()
            .args(["update-index", "--index-info"])
            .stdin(Stdio::from(fs::File::open(&input).unwrap())));
        let tree = text(ok(git().arg("write-tree")));
        let mut commit = git();
        commit.args(["commit-tree", &tree, "-m", "synthetic formerly tracked"]);
        for parent in parents {
            commit.args(["-p", parent]);
        }
        text(ok(&mut commit))
    };
    let published = commit(&enrolled, tracked, &[]);
    let checkpoint = commit(&plain, untracked, &[&published]);
    ok(git().args([
        "push",
        &history.origin,
        &format!("{published}:{REMOTE_REF}"),
    ]));
    ok(git().args(["update-ref", "refs/heads/main", &checkpoint]));
    (published, checkpoint)
}

// Git normalizes path arguments on macOS only.
#[cfg(target_os = "macos")]
#[test]
fn new_other_spelling_of_a_tracked_config_path_refuses() {
    let history = History::new();
    let decomposed = "config/app/cafe\u{301}";
    let (published, checkpoint) = formerly_tracked(&history, "config/app/caf\u{e9}", decomposed);
    ok(history
        .git(&history.store)
        .args(["config", "core.precomposeUnicode", "true"]));
    let (mut backup, log) = backup_with_batch(&history, "");
    let refused = backup.output().unwrap();
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "cannot verify history path {decomposed:?} in checkpoint {checkpoint}"
        )),
        "{stderr}"
    );
    assert!(!fs::read_to_string(log).unwrap().contains(" push "));
    assert_eq!(history.tip(&history.remote, REMOTE_REF), published);
}

#[test]
fn new_audit_never_runs_two_git_commands_at_once() {
    let history = History::new();
    let path = "config/app/payload";
    let (published, checkpoint) = formerly_tracked(&history, path, path);
    let (mut backup, log) = backup_with_batch(&history, "");
    let git = history.world.base().join("batch-git/git");
    // Serialize every call, and give up on one that cannot get its turn.
    let script = fs::read_to_string(&git).unwrap().replace(
        "exec \"$FIXTURE_REAL_GIT\" \"$@\"",
        "turn=0\nuntil mkdir \"$FIXTURE_GIT_LOG.lock\" 2>/dev/null; do\n\
         turn=$((turn + 1)); [ $turn -lt 100 ] || exit 99; sleep 0.1\ndone\n\
         \"$FIXTURE_REAL_GIT\" \"$@\"; status=$?\n\
         rmdir \"$FIXTURE_GIT_LOG.lock\"; exit $status",
    );
    fs::write(&git, script).unwrap();
    for (environment, diagnostic) in [
        ("0", "plaintext or invalid encrypted payload at"),
        // Git then refuses to look any path up.
        ("1", "cannot verify history path"),
    ] {
        let refused = backup
            .env("GIT_ICASE_PATHSPECS", environment)
            .output()
            .unwrap();
        let stderr = String::from_utf8(refused.stderr).unwrap();
        assert_eq!(refused.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains(&format!("{diagnostic} {path:?} in checkpoint {checkpoint}")),
            "{stderr}"
        );
    }
    let log = fs::read_to_string(log).unwrap();
    assert!(log.contains(" rev-list --timestamp ") && !log.contains(" push "));
    assert_eq!(history.tip(&history.remote, REMOTE_REF), published);
}

#[test]
fn new_batch_that_stays_after_its_output_ends_refuses() {
    let history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    let reader = history.world.base().join("batch-pid");
    // The reader would outlive the deadline, but not hold the test up forever.
    let (mut backup, log) = backup_with_batch(
        &history,
        "echo $$ > \"$FIXTURE_READY\"; exec 1>&-; exec sleep 60",
    );
    let start = Instant::now();
    let refused = backup.env("FIXTURE_READY", &reader).output().unwrap();
    assert!(start.elapsed() < Duration::from_secs(55));
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("git stopped answering while dots read the saved history"),
        "{stderr}"
    );
    assert!(!stderr.contains("separate MISE_STATE_DIR"), "{stderr}");
    let reader = fs::read_to_string(reader).unwrap();
    assert_eq!(
        unsafe { libc::kill(reader.trim_end().parse().unwrap(), 0) },
        -1
    );
    assert!(!fs::read_to_string(log).unwrap().contains(" push "));
    history.empty_remote(&tip);
}

#[test]
fn new_overridden_invalid_tree_depth_is_judged_by_git() {
    let mut history = History::new();
    history.configure(Some(true), true);
    let tip = history.save();
    ok(history
        .git(&history.store)
        .args(["config", "core.maxTreeDepth", "invalid"]));
    history.environment = vec![
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "core.maxTreeDepth"),
        ("GIT_CONFIG_VALUE_0", "2048"),
    ];
    let result = publication::preflight(
        |args, access| history.probe(args, access),
        |args| history.converse(args),
        BRANCH,
        &history.origin,
        &tip,
        false,
    );
    // Older versions of Git refuse the invalid value all the same.
    let listed = history
        .git(&history.store)
        .args(["ls-tree", "-r", &tip])
        .output()
        .unwrap();
    assert_eq!(
        result.is_ok(),
        listed.status.success(),
        "{:?}",
        result.err()
    );
}
