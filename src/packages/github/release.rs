use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    time::{Duration, Instant},
};

use glob::Pattern;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use toml_edit::Item;
use ureq::{
    Agent, Body, Error, RequestBuilder,
    http::{Response, Uri, header::LOCATION},
    typestate::WithoutBody,
};

use crate::{Ctx, Fail, run::Run};

use super::{Platform, archive::Format, digest_hex, failure, repo_name, tool_options};

const MAX_METADATA: u64 = 4 * 1024 * 1024;
const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
const GITHUB_API: &str = "https://api.github.com";
const MAX_REDIRECTS: u32 = 10;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Bytes per second that a download must average after its first minute.
const MIN_DOWNLOAD_RATE: u64 = 32 * 1024;

pub(super) struct Client {
    agent: Agent,
    token: Option<String>,
    timeout: Duration,
}

#[derive(Deserialize)]
pub(super) struct Release {
    url: String,
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
pub(super) struct Asset {
    pub name: String,
    id: u64,
    size: u64,
    digest: Option<String>,
    browser_download_url: String,
}

impl Client {
    pub fn new(ctx: &Ctx) -> Self {
        let token = ["GITHUB_TOKEN", "GH_TOKEN"]
            .into_iter()
            .filter_map(|name| ctx.env.get(name))
            .find(|token| !token.is_empty())
            .map(|token| token.to_string_lossy().into_owned());
        let agent = Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .user_agent("dots")
            .build()
            .into();
        Self {
            agent,
            token,
            timeout: REQUEST_TIMEOUT,
        }
    }

    pub fn latest(&self, repo: &str, run: &Run<'_>) -> Result<(String, Release), Fail> {
        let response = self.lookup(repo, run)?;
        let metadata = cancellable(run, move || {
            let mut metadata = Vec::new();
            response
                .into_body()
                .into_reader()
                .take(MAX_METADATA + 1)
                .read_to_end(&mut metadata)
                .map(|_| metadata)
        })?
        .map_err(|err| {
            failure(format!(
                "could not read GitHub release metadata for {repo}: {err}"
            ))
        })?;
        check_cancellation(run)?;
        if metadata.len() as u64 > MAX_METADATA {
            return Err(failure(
                "GitHub release metadata exceeds the inspection limit",
            ));
        }
        let release: Release = serde_json::from_slice(&metadata)
            .map_err(|err| failure(format!("invalid GitHub release metadata for {repo}: {err}")))?;
        if release.draft || release.prerelease || release.tag_name.is_empty() {
            return Err(failure(format!(
                "{repo} has no accessible stable GitHub release"
            )));
        }
        if release.assets.is_empty() {
            return Err(failure(format!(
                "{repo} publishes no downloadable release assets; source builds are not supported"
            )));
        }
        let canonical = canonical_repo(&release.url)
            .ok_or_else(|| failure("release metadata lacks an official GitHub release API URL"))?;
        Ok((canonical, release))
    }

    fn lookup(&self, repo: &str, run: &Run<'_>) -> Result<Response<Body>, Fail> {
        let mut url = format!("{GITHUB_API}/repos/{repo}/releases/latest");
        let unreachable = || failure(format!("could not reach the GitHub release API for {repo}"));
        let started = Instant::now();
        for _ in 0..=MAX_REDIRECTS {
            check_cancellation(run)?;
            let remaining = self.timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            let request = self
                .request(&url, "application/vnd.github+json")
                .config()
                .timeout_global(Some(remaining))
                .build();
            let response = cancellable(run, move || request.call())?
                .map_err(|err| match err {
                    Error::StatusCode(404) => failure(format!(
                        "{repo} has no accessible stable GitHub release; source builds are not supported"
                    )),
                    Error::StatusCode(status) => failure(format!(
                        "GitHub release lookup for {repo} failed (HTTP {status}); check GitHub access"
                    )),
                    _ => unreachable(),
                })?;
            if !response.status().is_redirection() {
                return Ok(response);
            }
            url = response
                .headers()
                .get(LOCATION)
                .and_then(|location| location.to_str().ok())
                .and_then(lookup_redirect)
                .ok_or_else(|| failure("GitHub release lookup redirected outside its HTTPS API"))?
                .to_string();
        }
        Err(unreachable())
    }

    pub fn download(&self, repo: &str, asset: &Asset, run: &Run<'_>) -> Result<File, Fail> {
        check_cancellation(run)?;
        validate_download_url(repo, &asset.browser_download_url)?;
        if asset.size > MAX_ARCHIVE {
            return Err(failure(
                "release archive exceeds the 512 MiB inspection limit",
            ));
        }
        let url = if self.token.is_some() {
            if asset.id == 0 {
                return Err(failure("release asset lacks a valid GitHub asset ID"));
            }
            format!(
                "https://api.github.com/repos/{repo}/releases/assets/{}",
                asset.id
            )
        } else {
            asset.browser_download_url.clone()
        };

        // Downloads can redirect to signed storage URLs. ureq removes Authorization.
        let request = self
            .request(&url, "application/octet-stream")
            .config()
            .max_redirects(MAX_REDIRECTS)
            // A large asset can take longer than the timeout while data keeps
            // arriving. The total limit only stops one that barely progresses.
            .timeout_resolve(Some(self.timeout))
            .timeout_connect(Some(self.timeout))
            .timeout_per_read(Some(self.timeout))
            .timeout_global(Some(
                self.timeout + Duration::from_secs(asset.size / MIN_DOWNLOAD_RATE),
            ))
            .build();
        let response = cancellable(run, move || request.call())?.map_err(|err| match err {
            Error::StatusCode(status) => failure(format!(
                "GitHub release archive download failed (HTTP {status})"
            )),
            _ => failure("could not download the GitHub release archive"),
        })?;
        let mut reader = response.into_body().into_reader();
        // The file has no name, so an abandoned download leaves nothing behind.
        let mut file = tempfile::tempfile().map_err(archive_io)?;
        let (mut file, size, digest) = cancellable(run, move || {
            let mut buffer = [0; 64 * 1024];
            let mut size = 0;
            let mut digest = Sha256::new();
            loop {
                let count = reader.read(&mut buffer).map_err(archive_io)?;
                if count == 0 {
                    return Ok((file, size, digest));
                }
                size += count as u64;
                if size > MAX_ARCHIVE {
                    return Err(failure(
                        "release archive exceeds the 512 MiB inspection limit",
                    ));
                }
                digest.update(&buffer[..count]);
                file.write_all(&buffer[..count]).map_err(archive_io)?;
            }
        })??;
        if size != asset.size {
            return Err(failure(
                "GitHub release archive size differs from its metadata",
            ));
        }
        if let Some(expected) = asset
            .digest
            .as_deref()
            .and_then(|digest| digest.strip_prefix("sha256:"))
            && !expected.eq_ignore_ascii_case(&digest_hex(digest.finalize()))
        {
            return Err(failure("GitHub release archive checksum mismatch"));
        }
        file.rewind().map_err(archive_io)?;
        Ok(file)
    }

    fn request(&self, url: &str, accept: &str) -> RequestBuilder<WithoutBody> {
        let request = self.agent.get(url).header("Accept", accept);
        match &self.token {
            Some(token) => request.header("Authorization", format!("Bearer {token}")),
            None => request,
        }
    }
}

fn lookup_redirect(location: &str) -> Option<Uri> {
    let uri: Uri = if location.starts_with('/') && !location.starts_with("//") {
        format!("{GITHUB_API}{location}").parse().ok()?
    } else {
        location.parse().ok()?
    };
    (uri.scheme_str() == Some("https")
        && uri
            .authority()
            .is_some_and(|authority| authority.as_str().eq_ignore_ascii_case("api.github.com")))
    .then_some(uri)
}

fn check_cancellation(run: &Run<'_>) -> Result<(), Fail> {
    if run.cancelled() {
        return Err(interrupted());
    }
    Ok(())
}

fn cancellable<T: Send + 'static>(
    run: &Run<'_>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Fail> {
    run.cancellable(work).ok_or_else(interrupted)
}

fn interrupted() -> Fail {
    Fail::new(130, "GitHub release resolution interrupted")
}

fn archive_io(error: io::Error) -> Fail {
    failure(format!(
        "could not read or stage the GitHub release archive: {error}"
    ))
}

fn canonical_repo(url: &str) -> Option<String> {
    let tail = url.strip_prefix("https://api.github.com/repos/")?;
    let (repo, id) = tail.rsplit_once("/releases/")?;
    (id.parse::<u64>().ok()? > 0).then_some(())?;
    repo_name(repo)
}

fn validate_download_url(repo: &str, url: &str) -> Result<(), Fail> {
    let invalid = || failure("asset is not an official GitHub release download");
    let uri: Uri = url.parse().map_err(|_| invalid())?;
    let parts: Vec<_> = uri.path().split('/').collect();
    if uri.scheme_str() != Some("https")
        || uri
            .authority()
            .is_none_or(|host| !host.as_str().eq_ignore_ascii_case("github.com"))
        || uri.query().is_some()
        || !matches!(parts.as_slice(),
            ["", owner, name, "releases", "download", tag, file]
                if format!("{owner}/{name}").eq_ignore_ascii_case(repo)
                    && !matches!(*tag, "" | "." | "..")
                    && !matches!(*file, "" | "." | "..")
        )
    {
        return Err(invalid());
    }
    Ok(())
}

impl Release {
    pub fn select(&self, pattern: Option<&Pattern>, platform: Platform) -> Result<&Asset, Fail> {
        let mut candidates = Vec::new();
        if let Some(pattern) = pattern {
            candidates.extend(
                self.assets
                    .iter()
                    .filter(|asset| pattern.matches(&asset.name)),
            );
        } else {
            let mut best = None;
            let mut unsupported = None;
            for asset in &self.assets {
                let Some(score) = score(&asset.name, platform) else {
                    continue;
                };
                if let Err(error) = Format::detect(&asset.name) {
                    unsupported.get_or_insert(error);
                    continue;
                }
                if best.is_none_or(|best| score > best) {
                    candidates.clear();
                    best = Some(score);
                }
                if best == Some(score) {
                    candidates.push(asset);
                }
            }
            if candidates.is_empty()
                && let Some(error) = unsupported
            {
                return Err(error);
            }
        }
        let [asset] = candidates.as_slice() else {
            let names = if candidates.is_empty() {
                self.assets.iter().collect::<Vec<_>>()
            } else {
                candidates
            };
            let names = names
                .iter()
                .map(|asset| asset.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(failure(format!(
                "cannot choose one release asset; use --asset NAME or GLOB. Available: {names}"
            )));
        };
        if matches!(asset.name.as_str(), "" | "." | "..")
            || !asset
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.+ -".contains(&byte))
        {
            return Err(failure(
                "release asset name contains unsupported characters",
            ));
        }
        Ok(asset)
    }

    pub fn declaration(
        &self,
        asset: &Asset,
        explicit: Option<&str>,
        platform: Platform,
        hook: Option<String>,
    ) -> Item {
        let (prefix, version) = tag_version(&self.tag_name);
        let automatic = [self.tag_name.as_str(), version]
            .into_iter()
            .filter(|candidate| !candidate.is_empty())
            .find_map(|candidate| wildcard_version(&asset.name, candidate))
            .filter(|pattern| {
                Pattern::new(pattern).is_ok_and(|pattern| {
                    self.assets
                        .iter()
                        .filter(|asset| pattern.matches(&asset.name))
                        .count()
                        == 1
                })
            });
        // mise handles '*' and '?' as wildcards and interprets '+' as a
        // regex metacharacter. Give it only the common wildcard subset or
        // an exact spelling of the selected asset.
        let portable_override = explicit.filter(|pattern| {
            pattern
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_. -?*".contains(&byte))
        });
        let pattern = match explicit {
            Some(_) => portable_override.unwrap_or(&asset.name),
            None => automatic.as_deref().unwrap_or(&asset.name),
        };
        let mise_pattern = pattern.replace('+', "[+]");
        tool_options(&mise_pattern, prefix, explicit.is_none(), platform, hook)
    }
}

fn score(name: &str, platform: Platform) -> Option<u8> {
    let name = name
        .to_ascii_lowercase()
        .replace("x86_64", "amd64")
        .replace("x86-64", "amd64");
    if [".sig", ".asc", ".exe"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
    {
        return None;
    }

    enum Family<'a> {
        Os(&'a str),
        Arch(&'a str),
    }
    use Family::{Arch, Os};

    let mut native_os = false;
    let mut native_arch = false;
    let mut universal = false;
    let mut needs_universal = false;
    for word in name.split(|c: char| !c.is_ascii_alphanumeric()) {
        let family = match word {
            "source" | "sources" | "checksum" | "checksums" | "sha256" | "sha512" | "debug"
            | "symbols" | "sbom" | "intoto" | "provenance" => return None,
            "universal" => {
                universal = true;
                continue;
            }
            "macos" | "darwin" | "osx" | "mac" => Os("macos"),
            "linux" | "ubuntu" | "debian" | "alpine" | "fedora" | "centos" | "rhel"
            | "archlinux" | "opensuse" | "suse" | "nixos" | "gentoo" | "rockylinux"
            | "almalinux" => Os("linux"),
            "windows" | "win" | "win32" | "win64" => Os("windows"),
            "freebsd" | "netbsd" | "openbsd" | "android" => Os(word),
            "aarch64" | "arm64" => Arch("aarch64"),
            "amd64" | "x64" => Arch("x86_64"),
            "arm" | "armv6" | "armv6l" | "armv7" | "armv7l" | "armhf" => Arch("arm"),
            "x86" | "i386" | "i486" | "i586" | "i686" | "386" => Arch("x86"),
            "riscv64" | "ppc64" | "ppc64le" | "powerpc64" | "powerpc64le" | "s390x"
            | "loongarch64" | "loong64" | "mips" | "mipsel" | "mipsle" | "mips64" | "mips64el"
            | "mips64le" | "sparc" | "sparc64" => Arch("other"),
            _ => continue,
        };
        match family {
            Os(os) if os == platform.os => native_os = true,
            Arch(arch) if arch == platform.arch => native_arch = true,
            Arch("x86_64" | "aarch64") => needs_universal = true,
            _ => return None,
        }
    }
    if needs_universal && !universal {
        return None;
    }
    Some(20 * u8::from(native_os) + 10 * u8::from(native_arch))
}

fn tag_version(tag: &str) -> (&str, &str) {
    for (index, byte) in tag.bytes().enumerate() {
        if !byte.is_ascii_digit()
            || tag
                .as_bytes()
                .get(index.wrapping_sub(1))
                .is_some_and(|byte| byte.is_ascii_digit() || *byte == b'.')
        {
            continue;
        }
        let (prefix, version) = tag.split_at(index);
        let numeric = version.split(['-', '+']).next().unwrap_or_default();
        if numeric
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
            && version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-+".contains(&byte))
        {
            return (prefix, version);
        }
    }
    ("", "")
}

fn wildcard_version(name: &str, version: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let (start, _) = name.match_indices(version).find(|(start, _)| {
        let end = start + version.len();
        let previous = bytes.get(start.wrapping_sub(1));
        let next = bytes.get(end);
        !previous.is_some_and(|byte| byte.is_ascii_digit() || *byte == b'.')
            && !next.is_some_and(u8::is_ascii_digit)
            && !(next == Some(&b'.') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit))
    })?;
    Some(format!(
        "{}*{}",
        &name[..start],
        &name[start + version.len()..]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::Sink;
    use crate::supervisor::tests::{bounded_fixture, fixture_context};
    use nix::libc;
    use ureq::{SendBody, http::Request, middleware::MiddlewareNext};

    const MAC: Platform = Platform {
        os: "macos",
        arch: "aarch64",
    };
    const LINUX: Platform = Platform {
        os: "linux",
        arch: "x86_64",
    };

    fn release(names: &[&str]) -> Release {
        Release {
            url: "https://api.github.com/repos/OWNER/tool/releases/42".to_owned(),
            tag_name: "release-v1.2.0".to_owned(),
            draft: false,
            prerelease: false,
            assets: names
                .iter()
                .map(|name| Asset {
                    name: name.to_string(),
                    id: 1,
                    size: 0,
                    digest: None,
                    browser_download_url: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn universal_only_allows_extra_x64_and_arm64_tokens() {
        assert_eq!(score("mac-x64-arm64-universal.zip", MAC), Some(30));
        assert_eq!(score("universal-x86_64-darwin.zip", MAC), Some(20));
        assert_eq!(score("mac-x64-arm64.zip", MAC), None);
        assert_eq!(score("mac-armhf-universal.zip", MAC), None);
        assert_eq!(score("mac-linux-universal.zip", MAC), None);
    }

    #[test]
    fn selects_native_asset_and_prefers_zip_to_matching_dmg() {
        let release = release(&[
            "Tool-linux-x86-64.tar.gz",
            "Tool-linux-arm64.tar.gz",
            "Tool-macos-universal.dmg",
            "Tool-macos-universal.zip",
            "Tool-macos-universal-checksums.txt",
            "Tool-macos-x64.zip",
        ]);
        assert_eq!(
            release.select(None, MAC).unwrap().name,
            "Tool-macos-universal.zip"
        );
        assert_eq!(
            release.select(None, LINUX).unwrap().name,
            "Tool-linux-x86-64.tar.gz"
        );
    }

    #[test]
    fn automatic_selection_prefers_a_supported_asset_to_a_more_specific_installer() {
        let mixed = release(&["Tool-macos-arm64.dmg", "Tool-macos-universal.zip"]);
        assert_eq!(
            mixed.select(None, MAC).unwrap().name,
            "Tool-macos-universal.zip"
        );
        let explicit = mixed
            .select(Some(&Pattern::new("*.dmg").unwrap()), MAC)
            .unwrap();
        assert!(super::super::archive::Format::detect(&explicit.name).is_err());
        let unsupported = release(&["Tool-macos-arm64.dmg"]);
        assert!(
            unsupported
                .select(None, MAC)
                .err()
                .unwrap()
                .diagnostic
                .contains("unsupported installer format")
        );
    }

    #[test]
    fn client_keeps_redirect_credentials_only_for_the_official_https_authority() {
        use crate::{Env, Flags, config::Root};

        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path();
        let env = Env {
            vars: super::super::test_env::private_environment(path, path, path)
                .into_iter()
                .collect(),
            cwd: path.to_owned(),
        };
        let ctx = Ctx {
            root: Root::resolve(&env).unwrap(),
            env,
            flags: Flags::default(),
        };
        let client = Client::new(&ctx);
        assert!(client.agent.config().https_only());
        assert_eq!(client.agent.config().max_redirects(), 0);
        assert_eq!(
            client.agent.config().redirect_auth_headers(),
            ureq::config::RedirectAuthHeaders::Never
        );
        let moved = "/repositories/42/releases/latest";
        let expected = format!("{GITHUB_API}{moved}");
        for location in [moved, &expected] {
            assert_eq!(lookup_redirect(location).unwrap().to_string(), expected);
        }
        for location in [
            "http://api.github.com/repositories/42/releases/latest",
            "https://api.github.com:8080/repositories/42/releases/latest",
            "https://downloads.example/releases/latest",
            "//downloads.example/releases/latest",
        ] {
            assert!(lookup_redirect(location).is_none(), "{location}");
        }
    }

    /// Interrupts the process, then never completes.
    fn stall() -> ! {
        assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
        loop {
            std::thread::park();
        }
    }

    struct StalledBody;

    impl Read for StalledBody {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            stall()
        }
    }

    #[test]
    fn interrupt_ends_a_stalled_request_or_body_at_once() {
        const TEST: &str =
            "packages::github::release::tests::interrupt_ends_a_stalled_request_or_body_at_once";
        const FLAG: &str = "DOTS_GITHUB_STALL_FIXTURE";
        if let Some(path) = std::env::var_os(FLAG) {
            let ctx = fixture_context(path.as_ref(), false);
            let mut release = release(&["tool.zip"]);
            let asset = &mut release.assets[0];
            asset.browser_download_url =
                "https://github.com/owner/tool/releases/download/v1/tool.zip".to_owned();
            for stall_body in [false, true] {
                let agent = Agent::config_builder()
                    .middleware(move |_: Request<SendBody>, _: MiddlewareNext<'_>| {
                        if !stall_body {
                            stall()
                        }
                        Ok(Response::new(Body::builder().reader(StalledBody)))
                    })
                    .build()
                    .into();
                let client = Client {
                    agent,
                    token: None,
                    timeout: REQUEST_TIMEOUT,
                };
                let run = Run::begin(&ctx, Sink::Unreported);
                let lookup = client.latest("owner/tool", &run).err().unwrap();
                assert_eq!(lookup.status, 130, "{}", lookup.diagnostic);
                drop(run);
                let run = Run::begin(&ctx, Sink::Unreported);
                let download = client
                    .download("owner/tool", &release.assets[0], &run)
                    .unwrap_err();
                assert_eq!(download.status, 130, "{}", download.diagnostic);
            }
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let output = bounded_fixture(fixture.path(), FLAG, TEST);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(fixture.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn download_allows_progress_but_rejects_dropped_and_stalled_connections() {
        const TIMEOUT: Duration = Duration::from_secs(2);
        const CHUNK: usize = 64 * 1024;

        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let agent = Agent::config_builder()
            .middleware(
                move |mut request: Request<SendBody>, next: MiddlewareNext<'_>| {
                    *request.uri_mut() = format!("http://{address}/").parse().unwrap();
                    next.handle(request)
                },
            )
            .proxy(None)
            .build()
            .into();
        let client = Client {
            agent,
            token: None,
            timeout: TIMEOUT,
        };
        let mut release = release(&["tool.zip"]);
        let asset = &mut release.assets[0];
        asset.size = 6 * CHUNK as u64;
        asset.browser_download_url =
            "https://github.com/owner/tool/releases/download/v1/tool.zip".to_owned();

        // Complete slowly, disconnect early, then leave a partial response open.
        std::thread::spawn(move || {
            for (chunks, stall) in [(6, false), (1, false), (1, true)] {
                let (mut stream, _) = server.accept().unwrap();
                let _ = stream.read(&mut [0; 4096]).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    6 * CHUNK
                )
                .unwrap();
                for _ in 0..chunks {
                    std::thread::sleep(TIMEOUT / 4);
                    stream.write_all(&[7; CHUNK]).unwrap();
                }
                if stall {
                    std::thread::sleep(TIMEOUT * 3);
                }
            }
        });

        let fixture = tempfile::tempdir().unwrap();
        let ctx = fixture_context(fixture.path(), false);
        let run = Run::begin(&ctx, Sink::Unreported);
        let started = Instant::now();
        let file = client.download("owner/tool", &release.assets[0], &run);
        assert!(started.elapsed() > TIMEOUT);
        assert_eq!(file.unwrap().metadata().unwrap().len(), 6 * CHUNK as u64);
        let dropped = client.download("owner/tool", &release.assets[0], &run);
        assert_eq!(dropped.unwrap_err().status, 1);
        let started = Instant::now();
        let stalled = client.download("owner/tool", &release.assets[0], &run);
        assert_eq!(stalled.unwrap_err().status, 1);
        assert!(started.elapsed() < TIMEOUT * 3);
    }

    #[test]
    fn refuses_ambiguous_selection_and_matches_explicit_globs() {
        let release = release(&[
            "one-macos-arm64.zip",
            "two-macos-arm64.zip",
            "other-linux-amd64.zip",
        ]);
        assert!(
            release
                .select(None, MAC)
                .err()
                .unwrap()
                .diagnostic
                .contains("--asset")
        );
        assert!(
            release
                .select(Some(&Pattern::new("*macos*").unwrap()), MAC)
                .is_err()
        );
        assert_eq!(
            release
                .select(Some(&Pattern::new("t?o-*").unwrap()), MAC)
                .unwrap()
                .name,
            "two-macos-arm64.zip"
        );
    }

    #[test]
    fn preserves_version_prefix_and_platform_specific_app_hook() {
        let release = release(&["Tool-1.2.0-macos-arm64.zip"]);
        let asset = release.select(None, MAC).unwrap();
        let item = release.declaration(
            asset,
            None,
            MAC,
            Some("dots install-release-app owner/tool".to_owned()),
        );
        assert_eq!(item["version"].as_str(), Some("latest"));
        assert_eq!(item["version_prefix"].as_str(), Some("release-v"));
        assert_eq!(
            item["platform_macos_arm64_asset_pattern"].as_str(),
            Some("Tool-*-macos-arm64.zip")
        );
        assert_eq!(item["postinstall"]["when"].as_str(), Some("always"));
        assert_eq!(item["strip_components"].as_integer(), Some(0));
        let cli = release.declaration(asset, Some("Tool-*.zip"), MAC, None);
        assert_eq!(cli["asset_pattern"].as_str(), Some("Tool-*.zip"));
        assert!(cli.get("postinstall").is_none());
    }

    #[test]
    fn declaration_matches_literal_plus_in_selected_asset() {
        let release = release(&["Tool+1.2.0-macos-arm64.zip", "Tool1.2.0-macos-arm64.zip"]);
        let explicit = "Tool+1.2.0-*.zip";
        let asset = release
            .select(Some(&Pattern::new(explicit).unwrap()), MAC)
            .unwrap();
        assert_eq!(
            release.declaration(asset, Some(explicit), MAC, None)["asset_pattern"].as_str(),
            Some("Tool[+]1.2.0-macos-arm64.zip")
        );
        assert_eq!(
            release.declaration(asset, None, MAC, None)["platform_macos_arm64_asset_pattern"]
                .as_str(),
            Some("Tool[+]*-macos-arm64.zip")
        );
    }

    #[test]
    fn checks_canonical_release_and_asset_origins() {
        let release = release(&[]);
        assert_eq!(canonical_repo(&release.url).as_deref(), Some("owner/tool"));
        assert!(
            validate_download_url(
                "owner/tool",
                "https://github.com/Owner/Tool/releases/download/v1/tool.zip"
            )
            .is_ok()
        );
        for url in [
            "https://invalid.example/owner/tool/releases/download/v1/tool.zip",
            "https://github.com/other/tool/releases/download/v1/tool.zip",
            "https://github.com/owner/tool/releases/download/v1/tool.zip?x=1",
        ] {
            assert!(validate_download_url("owner/tool", url).is_err(), "{url}");
        }
    }
}
