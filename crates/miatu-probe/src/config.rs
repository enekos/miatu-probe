use std::fmt;
use std::time::Duration;

use crate::Disabled;
use crate::sampler::Clock;

pub(crate) const DEFAULT_HZ: u32 = 99;
pub(crate) const MAX_HZ: u32 = 1000;
const DEFAULT_PERIOD: Duration = Duration::from_secs(60);
const MIN_PERIOD: Duration = Duration::from_millis(100);
const PROBE_NAME: &str = concat!("miatu-probe-rust/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Secret(String);

impl Secret {
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// The `Authorization` header value for `key`.
    pub(crate) fn bearer(key: &Secret) -> Secret {
        Secret(format!("Bearer {}", key.0))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// The server's address. A user and password in it are used, never printed.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ServerUrl(String);

impl ServerUrl {
    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ServerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(without_credentials(&self.0).as_deref().unwrap_or("***"))
    }
}

impl fmt::Debug for ServerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{self}\"")
    }
}

/// What the probe samples and where it sends it.
///
/// [`Config::from_env`] reads the `MIATU_*` variables; the setters override
/// them. A configuration without a URL or key is valid: [`crate::start`] then
/// returns an inert [`crate::Probe`].
#[derive(Debug, Clone)]
#[must_use]
pub struct Config {
    pub(crate) enabled: bool,
    pub(crate) url: Option<ServerUrl>,
    pub(crate) key: Option<Secret>,
    pub(crate) project: String,
    pub(crate) service: String,
    pub(crate) version: Option<String>,
    pub(crate) environment: Option<String>,
    pub(crate) revision: Option<String>,
    pub(crate) repository: Option<String>,
    pub(crate) hz: u32,
    pub(crate) clock: Clock,
    pub(crate) period: Duration,
    pub(crate) quiet: bool,
    pub(crate) request_timeout: Duration,
    pub(crate) flush_timeout: Duration,
    pub(crate) retry_min: Duration,
    pub(crate) retry_max: Duration,
    pub(crate) keep_empty_windows: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

impl Config {
    /// Defaults only; the environment is not read.
    pub fn new() -> Self {
        Self {
            enabled: true,
            url: None,
            key: None,
            project: "default".to_owned(),
            service: binary_name(),
            version: None,
            environment: None,
            revision: None,
            repository: None,
            hz: DEFAULT_HZ,
            clock: Clock::Cpu,
            period: DEFAULT_PERIOD,
            quiet: false,
            request_timeout: Duration::from_secs(10),
            flush_timeout: Duration::from_secs(5),
            retry_min: Duration::from_secs(1),
            retry_max: Duration::from_secs(60),
            keep_empty_windows: false,
        }
    }

    /// Reads `MIATU_URL`, `MIATU_KEY`, `MIATU_PROJECT`, `MIATU_SERVICE`,
    /// `MIATU_VERSION`, `MIATU_ENV`, `MIATU_REVISION`, `MIATU_REPOSITORY`,
    /// `MIATU_PROFILE_HZ`, `MIATU_PROFILE_PERIOD`, `MIATU_PROFILE_CLOCK` and `MIATU_PROBE`.
    ///
    /// Never fails: an unset, empty or unparsable variable keeps its default.
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let mut config = Self::new();
        config.enabled = !get("MIATU_PROBE").is_some_and(|v| v.eq_ignore_ascii_case("off"));
        config.url = get("MIATU_URL").map(ServerUrl);
        config.key = get("MIATU_KEY").map(Secret);
        if let Some(project) = get("MIATU_PROJECT") {
            config.project = project;
        }
        if let Some(service) = get("MIATU_SERVICE") {
            config.service = service;
        }
        config.version = get("MIATU_VERSION");
        config.environment = get("MIATU_ENV");
        config.revision = get("MIATU_REVISION")
            .or_else(|| first_of(&get, REVISION_VARIABLES))
            .or_else(git::revision);
        config.repository = get("MIATU_REPOSITORY")
            .or_else(|| ci_repository(&get))
            .or_else(git::origin)
            .and_then(|repository| without_credentials(&repository));
        if get("MIATU_PROJECT").is_none()
            && let Some(name) = config.repository.as_deref().and_then(repository_name)
        {
            config.project = name;
        }
        if let Some(hz) = get("MIATU_PROFILE_HZ").and_then(|v| v.parse::<u32>().ok()) {
            config = config.hz(hz);
        }
        if get("MIATU_PROFILE_CLOCK").is_some_and(|v| v.eq_ignore_ascii_case("wall")) {
            config.clock = Clock::Wall;
        }
        if let Some(seconds) = get("MIATU_PROFILE_PERIOD").and_then(|v| v.parse::<f64>().ok())
            && seconds.is_finite()
            && seconds > 0.0
        {
            config = config.period(Duration::from_secs_f64(seconds.min(86_400.0)));
        }
        config
    }

    /// `false` is `MIATU_PROBE=off`.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Server origin, `http://` or `https://`.
    pub fn url(mut self, url: impl Into<String>) -> Self {
        self.url = Some(ServerUrl(url.into()));
        self
    }

    /// Ingest key. Never printed by `Debug`.
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(Secret(key.into()));
        self
    }

    pub fn project(mut self, project: impl Into<String>) -> Self {
        self.project = project.into();
        self
    }

    pub fn service(mut self, service: impl Into<String>) -> Self {
        self.service = service.into();
        self
    }

    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    pub fn environment(mut self, environment: impl Into<String>) -> Self {
        self.environment = Some(environment.into());
        self
    }

    pub fn revision(mut self, revision: impl Into<String>) -> Self {
        self.revision = Some(revision.into());
        self
    }

    /// Repository URL. A user, password or token in it is left out.
    pub fn repository(mut self, repository: impl Into<String>) -> Self {
        self.repository = without_credentials(&repository.into());
        self
    }

    /// CPU samples per second of process CPU time, clamped to 1..=1000.
    pub fn hz(mut self, hz: u32) -> Self {
        self.hz = hz.clamp(1, MAX_HZ);
        self
    }

    /// What the timer counts: CPU time (default) or, on Linux, wall time per
    /// thread (`MIATU_PROFILE_CLOCK=wall`). Wall-clock profiles show where
    /// threads wait as well as where they run; each sampled thread costs
    /// `hz` signals a second, idle or not, and its blocking system calls see
    /// `EINTR` more often.
    pub fn clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Length of one uploaded window, at least 100 ms.
    pub fn period(mut self, period: Duration) -> Self {
        self.period = period.max(MIN_PERIOD);
        self
    }

    /// Silences the once-per-kind diagnostics on stderr.
    pub fn quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    /// Upper bound for one upload attempt.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Upper bound for the uploads attempted while the probe stops.
    pub fn flush_timeout(mut self, timeout: Duration) -> Self {
        self.flush_timeout = timeout;
        self
    }

    /// First and largest delay between retries of a batch the server did not take.
    pub fn retry_backoff(mut self, min: Duration, max: Duration) -> Self {
        self.retry_min = min;
        self.retry_max = max.max(min);
        self
    }

    pub(crate) fn keep_empty_windows(mut self) -> Self {
        self.keep_empty_windows = true;
        self
    }

    pub(crate) fn period_nanos(&self) -> u64 {
        1_000_000_000 / u64::from(self.hz.max(1))
    }

    pub(crate) fn endpoint(&self) -> Result<String, Disabled> {
        let url = self.url.as_ref().ok_or(Disabled::MissingUrl)?.expose();
        let origin = url.trim_end_matches('/');
        let rest = if let Some(rest) = origin.strip_prefix("https://") {
            if cfg!(not(feature = "https")) {
                return Err(Disabled::HttpsUnsupported);
            }
            rest
        } else if let Some(rest) = origin.strip_prefix("http://") {
            rest
        } else {
            return Err(Disabled::InvalidUrl);
        };
        if rest.is_empty() || rest.contains(['?', '#', ' ']) || self.service.is_empty() {
            return Err(Disabled::InvalidUrl);
        }

        let mut out = String::with_capacity(origin.len() + 128);
        out.push_str(origin);
        out.push_str("/api/projects/");
        percent_encode(&self.project, &mut out);
        out.push_str("/profiles?service=");
        percent_encode(&self.service, &mut out);
        out.push_str("&runtime=rust");
        let optional = [
            ("version", self.version.as_deref()),
            ("env", self.environment.as_deref()),
            ("revision", self.revision.as_deref()),
            ("repository", self.repository.as_deref()),
            ("probe", Some(PROBE_NAME)),
        ];
        for (name, value) in optional {
            if let Some(value) = value {
                out.push('&');
                out.push_str(name);
                out.push('=');
                percent_encode(value, &mut out);
            }
        }
        Ok(out)
    }
}

/// Commit variables CI systems and hosts set, most specific first.
const REVISION_VARIABLES: &[&str] = &[
    "GITHUB_SHA",
    "CI_COMMIT_SHA",
    "CIRCLE_SHA1",
    "BUILDKITE_COMMIT",
    "VERCEL_GIT_COMMIT_SHA",
    "RENDER_GIT_COMMIT",
    "RAILWAY_GIT_COMMIT_SHA",
    "SOURCE_VERSION",
    "GIT_COMMIT",
    "COMMIT_SHA",
];

fn first_of(get: &impl Fn(&str) -> Option<String>, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| get(name))
}

/// The repository URL a CI system names.
fn ci_repository(get: &impl Fn(&str) -> Option<String>) -> Option<String> {
    if let Some(repository) = get("GITHUB_REPOSITORY") {
        let server = get("GITHUB_SERVER_URL").unwrap_or_else(|| "https://github.com".to_owned());
        return Some(format!("{}/{repository}", server.trim_end_matches('/')));
    }
    first_of(
        get,
        &[
            "CI_PROJECT_URL",
            "CIRCLE_REPOSITORY_URL",
            "BUILDKITE_REPO",
            "VERCEL_GIT_REPO_SLUG",
        ],
    )
}

/// `url` without the user and password or token CI systems put in clone URLs;
/// `git@host:path` names no secret and stays. `None` when an `@` is left that
/// could still end a credential.
fn without_credentials(url: &str) -> Option<String> {
    let (scheme, rest) = match url.find("://") {
        Some(at) => url.split_at(at + 3),
        None => ("", url),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let (user, bare) = rest.split_at(authority.rfind('@').map_or(0, |at| at + 1));
    if bare.contains('@') {
        return None;
    }
    let user = if user == "git@" { user } else { "" };
    Some(format!("{scheme}{user}{bare}"))
}

/// `acme/api.git`, `git@github.com:acme/api.git` and `https://…/api` are `api`.
pub(crate) fn repository_name(repository: &str) -> Option<String> {
    let last = repository
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()?
        .trim_end_matches(".git");
    (!last.is_empty()).then(|| last.to_owned())
}

/// The checkout the process runs in, read from `.git` without running git.
mod git {
    use std::path::{Path, PathBuf};

    const MAX_FILE_BYTES: u64 = 1024 * 1024;

    fn read(path: &Path) -> Option<String> {
        let meta = std::fs::metadata(path).ok()?;
        if meta.len() > MAX_FILE_BYTES {
            return None;
        }
        std::fs::read_to_string(path).ok()
    }

    /// The `.git` directory at or above the working directory; a worktree's
    /// `.git` file is followed to its own directory.
    pub(super) fn directory() -> Option<PathBuf> {
        let mut at = std::env::current_dir().ok()?;
        loop {
            let candidate = at.join(".git");
            if candidate.is_dir() {
                return Some(candidate);
            }
            if candidate.is_file() {
                let text = read(&candidate)?;
                let target = text.strip_prefix("gitdir:")?.trim();
                return Some(at.join(target));
            }
            if !at.pop() {
                return None;
            }
        }
    }

    /// The commit `HEAD` points at.
    pub(super) fn revision() -> Option<String> {
        let git = directory()?;
        let head = read(&git.join("HEAD"))?;
        let head = head.trim();
        let Some(reference) = head.strip_prefix("ref:").map(str::trim) else {
            return valid(head);
        };
        // A worktree keeps refs in the common directory.
        let common =
            read(&git.join("commondir")).map_or_else(|| git.clone(), |dir| git.join(dir.trim()));
        for base in [&git, &common] {
            if let Some(sha) = read(&base.join(reference)) {
                return valid(sha.trim());
            }
            if let Some(packed) = read(&base.join("packed-refs")) {
                let found = packed.lines().find_map(|line| {
                    let (sha, name) = line.split_once(' ')?;
                    (name == reference).then(|| sha.to_owned())
                });
                if let Some(sha) = found {
                    return valid(&sha);
                }
            }
        }
        None
    }

    /// The `origin` remote's URL.
    pub(super) fn origin() -> Option<String> {
        let git = directory()?;
        let common =
            read(&git.join("commondir")).map_or_else(|| git.clone(), |dir| git.join(dir.trim()));
        let config = read(&common.join("config"))?;
        let mut in_origin = false;
        for line in config.lines().map(str::trim) {
            if line.starts_with('[') {
                in_origin = line == "[remote \"origin\"]";
            } else if in_origin && let Some(url) = line.strip_prefix("url") {
                let url = url.trim_start().strip_prefix('=')?.trim();
                // Credentials never leave the process.
                return (!url.contains('@') || url.starts_with("git@")).then(|| url.to_owned());
            }
        }
        None
    }

    fn valid(sha: &str) -> Option<String> {
        (sha.len() >= 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then(|| sha.to_owned())
    }
}

/// One line saying what a started probe sends where.
pub(crate) fn describe(config: &Config, origin: &str) -> String {
    let short = |v: &Option<String>| {
        v.as_deref()
            .map_or_else(|| "-".to_owned(), |v| v.chars().take(12).collect())
    };
    let clock = match config.clock {
        Clock::Cpu => "cpu",
        Clock::Wall => "wall",
    };
    format!(
        "profiling service={} project={} env={} revision={} to {origin}: {clock} at {} Hz, {:.0} s windows",
        config.service,
        config.project,
        config.environment.as_deref().unwrap_or("production"),
        short(&config.revision),
        config.hz,
        config.period.as_secs_f64(),
    )
}

pub(crate) fn probe_name() -> &'static str {
    PROBE_NAME
}

fn binary_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn percent_encode(value: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Config {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Config::from_lookup(|name| {
            owned
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        })
    }

    #[test]
    fn defaults_match_the_wire_contract() {
        let config = env(&[]);
        assert!(config.enabled);
        assert_eq!(config.url, None);
        assert_eq!(config.key, None);
        assert_eq!(config.hz, 99);
        assert_eq!(config.period, Duration::from_secs(60));
        assert!(!config.service.is_empty());
        assert_eq!(config.endpoint(), Err(Disabled::MissingUrl));
    }

    #[test]
    fn environment_is_read_and_setters_override_it() {
        let config = env(&[
            ("MIATU_URL", "http://127.0.0.1:4600/"),
            ("MIATU_KEY", "k-1"),
            ("MIATU_PROJECT", "join core"),
            ("MIATU_SERVICE", "gateway"),
            ("MIATU_VERSION", "1.2.3"),
            ("MIATU_ENV", "staging"),
            ("MIATU_REVISION", "abc123"),
            ("MIATU_REPOSITORY", "https://github.com/a/b?x=1&y=2"),
            ("MIATU_PROFILE_HZ", "250"),
            ("MIATU_PROFILE_PERIOD", "10"),
        ])
        .service("data");
        assert_eq!(config.hz, 250);
        assert_eq!(config.period, Duration::from_secs(10));
        assert_eq!(
            config.endpoint().unwrap(),
            format!(
                "http://127.0.0.1:4600/api/projects/join%20core/profiles?service=data&runtime=rust\
                 &version=1.2.3&env=staging&revision=abc123\
                 &repository=https%3A%2F%2Fgithub.com%2Fa%2Fb%3Fx%3D1%26y%3D2&probe=miatu-probe-rust%2F{}",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    #[test]
    fn revision_repository_and_project_default_from_ci() {
        let config = env(&[
            ("GITHUB_SHA", "0123456789abcdef0123456789abcdef01234567"),
            ("GITHUB_REPOSITORY", "acme/api"),
        ]);
        assert_eq!(
            config.revision.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(
            config.repository.as_deref(),
            Some("https://github.com/acme/api")
        );
        assert_eq!(config.project, "api");

        let config = env(&[
            ("CIRCLE_SHA1", "abc"),
            ("MIATU_REVISION", "def"),
            ("MIATU_PROJECT", "core"),
            ("CI_PROJECT_URL", "https://gitlab.com/acme/web"),
        ]);
        assert_eq!(config.revision.as_deref(), Some("def"));
        assert_eq!(config.project, "core");
        assert_eq!(
            config.repository.as_deref(),
            Some("https://gitlab.com/acme/web")
        );
    }

    #[test]
    fn credentials_in_urls_stay_in_the_process() {
        for (given, kept) in [
            (
                "https://x-access-token:ghp_1@github.com/a/b.git",
                Some("https://github.com/a/b.git"),
            ),
            (
                "https://ghp_1@github.com/a/b",
                Some("https://github.com/a/b"),
            ),
            (
                "https://u:p@ss@github.com/a/b",
                Some("https://github.com/a/b"),
            ),
            ("ghp_1@github.com:a/b.git", Some("github.com:a/b.git")),
            ("https://u:p/q@github.com/a/b", None),
            ("git@github.com:a/b.git", Some("git@github.com:a/b.git")),
            ("ssh://git@github.com/a/b", Some("ssh://git@github.com/a/b")),
            (
                "https://github.com/a/b?x=1",
                Some("https://github.com/a/b?x=1"),
            ),
            ("a/b", Some("a/b")),
        ] {
            assert_eq!(without_credentials(given).as_deref(), kept, "{given}");
            for name in [
                "MIATU_REPOSITORY",
                "BUILDKITE_REPO",
                "CIRCLE_REPOSITORY_URL",
            ] {
                let config = env(&[(name, given), ("GITHUB_REPOSITORY", "")]);
                assert_eq!(config.repository.as_deref(), kept, "{name}");
            }
            assert_eq!(Config::new().repository(given).repository.as_deref(), kept);
        }

        let config = env(&[
            ("MIATU_URL", "https://user:s3cret@miatu.example"),
            ("MIATU_KEY", "k"),
        ]);
        let url = config.url.as_ref().unwrap();
        let said = format!("{config:?} {}", describe(&config, &url.to_string()));
        assert!(said.contains("https://miatu.example"), "{said}");
        assert!(!said.contains("s3cret"), "{said}");
        // The request itself still signs in to the proxy in front.
        assert!(
            config
                .endpoint()
                .unwrap()
                .starts_with("https://user:s3cret@")
        );
    }

    #[test]
    fn repository_names() {
        for (url, name) in [
            ("git@github.com:acme/api.git", "api"),
            ("https://github.com/acme/api/", "api"),
            ("api", "api"),
        ] {
            assert_eq!(repository_name(url).as_deref(), Some(name));
        }
        assert_eq!(repository_name(""), None);
    }

    #[test]
    fn this_checkout_is_found_without_git() {
        // The tests run inside the repository, unless it is mounted without
        // its `.git` (a container).
        if git::directory().is_none_or(|dir| !dir.exists()) {
            return;
        }
        let revision = git::revision();
        assert!(
            revision.as_ref().is_some_and(|r| r.len() == 40),
            "{revision:?}"
        );
    }

    #[test]
    fn off_and_bad_values() {
        assert!(!env(&[("MIATU_PROBE", "OFF")]).enabled);
        assert!(env(&[("MIATU_PROBE", "on")]).enabled);
        let config = env(&[
            ("MIATU_PROFILE_HZ", "fast"),
            ("MIATU_PROFILE_PERIOD", "-3"),
            ("MIATU_URL", "  "),
        ]);
        assert_eq!(config.hz, 99);
        assert_eq!(config.period, Duration::from_secs(60));
        assert_eq!(config.url, None);
        assert_eq!(env(&[("MIATU_PROFILE_HZ", "100000")]).hz, 1000);
        assert_eq!(env(&[("MIATU_PROFILE_HZ", "0")]).hz, 1);
    }

    #[test]
    fn url_scheme_is_checked() {
        let config = Config::new().key("k");
        assert_eq!(
            config.clone().url("ftp://x").endpoint(),
            Err(Disabled::InvalidUrl)
        );
        assert_eq!(
            config.clone().url("http://").endpoint(),
            Err(Disabled::InvalidUrl)
        );
        assert_eq!(
            config.clone().url("http://h/?q=1").endpoint(),
            Err(Disabled::InvalidUrl)
        );
        assert!(
            config
                .url("http://h:1/base/")
                .endpoint()
                .unwrap()
                .starts_with("http://h:1/base/api/projects/default/profiles?")
        );
    }

    #[test]
    fn key_is_not_printed() {
        let printed = format!("{:?}", Config::new().key("super-secret"));
        assert!(!printed.contains("super-secret"));
    }
}
