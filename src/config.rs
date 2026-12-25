//! Config loading: TOML -> structs, with [defaults] merged into each repo.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeKind {
    Docker,
    AppleContainer,
}

impl RuntimeKind {
    pub fn name(self) -> &'static str {
        match self {
            RuntimeKind::Docker => "docker",
            RuntimeKind::AppleContainer => "apple-container",
        }
    }
}

/// Postgres 17 and Redis 7 (alpine) take 0.55 GiB there, compressed layers and unpacked;
/// this leaves room for larger images.
const DEFAULT_DOCKER_TMPFS_GB: u64 = 4;

#[derive(Debug, Clone, Deserialize, Default)]
struct RepoDefaults {
    runtime: Option<RuntimeKind>,
    labels: Option<Vec<String>>,
    image: Option<String>,
    reserved: Option<u32>,
    warm: Option<u32>,
    warm_for_min: Option<u64>,
    max: Option<u32>,
    job_timeout_min: Option<u64>,
    caffeinate: Option<bool>,
    registry_mirror: Option<String>,
    docker_layer_cache: Option<bool>,
    cpus: Option<f64>,
    memory_gb: Option<u64>,
    gpu: Option<bool>,
    docker_tmpfs_gb: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
struct RepoEntry {
    repo: String,
    #[serde(flatten)]
    overrides: RepoDefaults,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct SupervisorSection {
    dashboard_port: Option<u16>,
    max_total_runners: Option<u32>,
    data_dir: Option<String>,
    keep_failed_workspaces: Option<u32>,
    failed_workspaces_max_age_days: Option<u64>,
    failed_workspaces_max_mb: Option<u64>,
    keep_job_logs: Option<u32>,
    job_logs_max_age_days: Option<u64>,
    job_logs_max_mb: Option<u64>,
    job_history_days: Option<u64>,
    event_history_days: Option<u64>,
    service_log_max_mb: Option<u64>,
    service_log_backups: Option<u32>,
    poll_interval_s: Option<u64>,
    docker_cache_max_age_days: Option<u64>,
    build_cache_max_gb: Option<u64>,
    min_available_memory_gb: Option<u64>,
    dockerd_stall_s: Option<u64>,
    lease_slice: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct AuthSection {
    source: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ToolchainsSection {
    python: Option<OneOrMany>,
    node: Option<String>,
    rust: Option<Vec<String>>,
    cargo_tools: Option<Vec<String>>,
}

/// `python = "3.13.1"` or `python = ["3.13.1", "3.14.2"]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    #[serde(default)]
    supervisor: SupervisorSection,
    #[serde(default)]
    auth: AuthSection,
    #[serde(default)]
    toolchains: ToolchainsSection,
    #[serde(default)]
    defaults: RepoDefaults,
    #[serde(default)]
    repos: Vec<RepoEntry>,
    #[serde(default)]
    monitors: Vec<MonitorConfig>,
}

/// A local CI guardrail. Scope fields are exact matches; `log_pattern` is a
/// regular expression evaluated against the captured worker log.
#[derive(Debug, Clone, Deserialize)]
pub struct MonitorConfig {
    pub name: String,
    pub repo: Option<String>,
    pub workflow: Option<String>,
    pub job_name: Option<String>,
    pub branch: Option<String>,
    pub duration_min: Option<u64>,
    pub consecutive_failures: Option<u32>,
    #[serde(default)]
    pub oom: bool,
    pub log_pattern: Option<String>,
    #[serde(default)]
    pub retain_workspace: bool,
}

#[derive(Debug, Clone)]
pub struct RepoConfig {
    pub repo: String, // "owner/name"
    pub runtime: RuntimeKind,
    pub labels: Vec<String>,
    pub image: String,
    /// Listeners kept alive 24/7 regardless of activity (0 = none; the
    /// default, so an idle machine runs no containers at all).
    pub reserved: u32,
    /// Listeners kept alive for `warm_for_min` after the repo's last job, so
    /// a burst of pushes gets push-latency pickups without paying for a
    /// warm runner overnight.
    pub warm: u32,
    /// Length of that post-job warm window, in minutes. Doubles as how long
    /// any idle listener above the 24/7 floor survives before decaying.
    pub warm_for_min: u64,
    /// Burst ceiling: the poller may scale up to this many concurrent runners.
    pub max: u32,
    pub job_timeout_min: u64,
    pub caffeinate: bool,
    pub registry_mirror: Option<String>,
    /// Give each concurrency slot a persistent volume: it holds the slot's build
    /// cache, and with `docker_tmpfs_gb = 0` the inner Docker's images too.
    pub docker_layer_cache: bool,
    /// Docker `--cpus` for each runner container (its jobs and their service
    /// containers share it). None = no limit.
    pub cpus: Option<f64>,
    /// Docker `--memory` for each runner container, in GiB. None = no limit.
    pub memory_gb: Option<u64>,
    /// Give the runner's jobs the host GPU's render nodes (/dev/dri): the image has
    /// Mesa's GL and Vulkan drivers, and the entrypoint adds `runner` to the nodes'
    /// groups. Docker on Linux only.
    pub gpu: bool,
    /// Keep the inner Docker's data (service images and containers) on a tmpfs of at
    /// most this many GiB rather than on disk, so creating and removing service
    /// containers never waits on the disk. The pages count against `memory_gb`.
    /// 0 = on disk (the slot volume, or an anonymous volume). Docker only.
    pub docker_tmpfs_gb: u64,
}

impl RepoConfig {
    pub fn slug(&self) -> String {
        self.repo.replace('/', "-")
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub dashboard_port: u16,
    pub max_total_runners: u32,
    pub data_dir: PathBuf,
    /// How many failed-job workspaces to keep as post-mortem images (0 = off).
    pub keep_failed_workspaces: u32,
    /// Optional maximum age and aggregate size for post-mortem images.
    pub failed_workspaces_max_age_days: Option<u64>,
    pub failed_workspaces_max_bytes: Option<u64>,
    /// How many jobs' captured log dirs to keep (oldest pruned at reap).
    pub keep_job_logs: u32,
    /// Optional maximum age and aggregate size for captured job directories.
    pub job_logs_max_age_days: Option<u64>,
    pub job_logs_max_bytes: Option<u64>,
    /// Completed job metadata older than this is pruned once artifacts are gone.
    pub job_history_days: u64,
    pub event_history_days: u64,
    /// Rotation policy used by the installed launchd service log.
    pub service_log_max_bytes: u64,
    pub service_log_backups: u32,
    /// Queued-jobs poll cadence for repos that can burst (max > reserved). An
    /// unchanged answer costs none of GitHub's hourly requests (github.rs).
    pub poll_interval_s: u64,
    /// Remove unused per-slot Docker caches after this many days (0 = off).
    pub docker_cache_max_age_days: u64,
    /// A slot's build cache (`HOMERUNNER_BUILD_CACHE`) is wiped at runner start
    /// once it grows past this many GiB.
    pub build_cache_max_gb: u64,
    /// Don't start another runner while the host's MemAvailable, less what running
    /// jobs are still expected to use, is below this many GiB, so a burst of heavy
    /// jobs queues instead of swapping (0 = off).
    pub min_available_memory_gb: u64,
    /// Hold new runners while a container create or removal has been running
    /// this many seconds: dockerd is stalled on the disk (0 = off).
    pub dockerd_stall_s: u64,
    /// The systemd user slice a project's local builds run in, with `{project}` in
    /// its name. A CPU lease raises its weight along with the project's runners'.
    pub lease_slice: Option<String>,
    pub auth_source: String,
    /// Python versions baked into the Actions tool cache.
    pub python_versions: Vec<String>,
    pub node_version: String,
    /// Rust toolchains baked into the image; the first is rustup's default.
    pub rust_toolchains: Vec<String>,
    /// `cargo install --locked` arguments, one tool each, baked into the image.
    pub cargo_tools: Vec<String>,
    pub repos: Vec<RepoConfig>,
    pub monitors: Vec<MonitorConfig>,
}

impl Config {
    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("homerunner.db")
    }
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

pub fn load(path: &Path) -> Result<Config> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("config file not found: {}", path.display()))?;
    let raw: RawConfig = toml::from_str(&raw).context("invalid config TOML")?;
    let d = &raw.defaults;

    let mut repos = Vec::new();
    for entry in &raw.repos {
        if !entry.repo.contains('/') {
            bail!(
                "[[repos]] entry needs repo = \"owner/name\", got: {}",
                entry.repo
            );
        }
        let o = &entry.overrides;
        repos.push(RepoConfig {
            repo: entry.repo.clone(),
            runtime: o.runtime.or(d.runtime).unwrap_or(RuntimeKind::Docker),
            labels: o
                .labels
                .clone()
                .or_else(|| d.labels.clone())
                .unwrap_or_else(|| vec!["self-hosted".into(), "linux".into(), "x64".into()]),
            image: o
                .image
                .clone()
                .or_else(|| d.image.clone())
                .unwrap_or_else(|| crate::image::DEFAULT_IMAGE.into()),
            reserved: o.reserved.or(d.reserved).unwrap_or(0),
            warm: o.warm.or(d.warm).unwrap_or(1),
            warm_for_min: o.warm_for_min.or(d.warm_for_min).unwrap_or(30),
            max: o.max.or(d.max).unwrap_or(2),
            job_timeout_min: o.job_timeout_min.or(d.job_timeout_min).unwrap_or(120),
            caffeinate: o
                .caffeinate
                .or(d.caffeinate)
                .unwrap_or(cfg!(target_os = "macos")),
            registry_mirror: o
                .registry_mirror
                .clone()
                .or_else(|| d.registry_mirror.clone()),
            docker_layer_cache: o
                .docker_layer_cache
                .or(d.docker_layer_cache)
                .unwrap_or(false),
            cpus: o.cpus.or(d.cpus),
            memory_gb: o.memory_gb.or(d.memory_gb),
            gpu: o.gpu.or(d.gpu).unwrap_or(false),
            docker_tmpfs_gb: o.docker_tmpfs_gb.or(d.docker_tmpfs_gb).unwrap_or(
                if o.runtime.or(d.runtime).unwrap_or(RuntimeKind::Docker) == RuntimeKind::Docker {
                    DEFAULT_DOCKER_TMPFS_GB
                } else {
                    0
                },
            ),
        });
    }
    if repos.is_empty() {
        bail!("no [[repos]] configured");
    }
    for rc in &repos {
        if rc.max < rc.reserved {
            bail!(
                "repo {}: max ({}) must be >= reserved ({})",
                rc.repo,
                rc.max,
                rc.reserved
            );
        }
        if rc.max < rc.warm {
            bail!(
                "repo {}: max ({}) must be >= warm ({})",
                rc.repo,
                rc.max,
                rc.warm
            );
        }
        if rc.max == 0 {
            bail!("repo {}: max must be at least 1", rc.repo);
        }
        if rc.cpus.is_some_and(|cpus| cpus.is_nan() || cpus <= 0.0) {
            bail!("repo {}: cpus must be greater than 0", rc.repo);
        }
        if rc.gpu && rc.runtime != RuntimeKind::Docker {
            bail!(
                "repo {}: gpu currently requires runtime = \"docker\"",
                rc.repo
            );
        }
        if rc.memory_gb == Some(0) {
            bail!("repo {}: memory_gb must be at least 1", rc.repo);
        }
        if rc.docker_tmpfs_gb > 0
            && rc
                .memory_gb
                .is_some_and(|memory| rc.docker_tmpfs_gb >= memory)
        {
            bail!(
                "repo {}: docker_tmpfs_gb ({}) must be below memory_gb ({}), which it counts against",
                rc.repo,
                rc.docker_tmpfs_gb,
                rc.memory_gb.unwrap_or_default()
            );
        }
        if rc.docker_layer_cache && rc.runtime != RuntimeKind::Docker {
            bail!(
                "repo {}: docker_layer_cache currently requires runtime = \"docker\"",
                rc.repo
            );
        }
    }
    if raw.supervisor.service_log_max_mb == Some(0) {
        bail!("service_log_max_mb must be at least 1");
    }
    for monitor in &raw.monitors {
        if monitor.name.trim().is_empty() {
            bail!("[[monitors]] name must not be empty");
        }
        if monitor.duration_min == Some(0) {
            bail!("monitor {}: duration_min must be at least 1", monitor.name);
        }
        if monitor.consecutive_failures == Some(0) {
            bail!(
                "monitor {}: consecutive_failures must be at least 1",
                monitor.name
            );
        }
        if let Some(pattern) = &monitor.log_pattern {
            regex::Regex::new(pattern)
                .with_context(|| format!("monitor {}: invalid log_pattern", monitor.name))?;
        }
        if monitor.duration_min.is_none()
            && monitor.consecutive_failures.is_none()
            && !monitor.oom
            && monitor.log_pattern.is_none()
        {
            bail!("monitor {} has no trigger", monitor.name);
        }
    }

    let rust_toolchains = raw.toolchains.rust.unwrap_or_else(|| vec!["stable".into()]);
    if rust_toolchains.is_empty() {
        bail!("toolchains.rust must name at least one toolchain");
    }
    for toolchain in &rust_toolchains {
        if toolchain.is_empty() || toolchain.contains(char::is_whitespace) {
            bail!("toolchains.rust: invalid toolchain name {toolchain:?}");
        }
    }
    let python_versions = match raw.toolchains.python {
        None => vec!["3.13.1".to_string()],
        Some(OneOrMany::One(version)) => vec![version],
        Some(OneOrMany::Many(versions)) => versions,
    };
    if python_versions.is_empty() {
        bail!("toolchains.python must name at least one version");
    }
    for version in &python_versions {
        if !version.chars().all(|c| c.is_ascii_digit() || c == '.') || version.is_empty() {
            bail!("toolchains.python: invalid version {version:?}");
        }
    }
    let cargo_tools = raw.toolchains.cargo_tools.unwrap_or_default();
    for tool in &cargo_tools {
        // `;` separates tools in the image's build argument.
        if tool.trim().is_empty() || tool.contains([';', '\n']) {
            bail!("toolchains.cargo_tools: invalid entry {tool:?}");
        }
    }

    let data_dir = expand_tilde(
        raw.supervisor
            .data_dir
            .as_deref()
            .unwrap_or("~/.local/share/homerunner"),
    );
    std::fs::create_dir_all(&data_dir)?;

    Ok(Config {
        dashboard_port: raw.supervisor.dashboard_port.unwrap_or(4123),
        max_total_runners: raw.supervisor.max_total_runners.unwrap_or(4),
        keep_failed_workspaces: raw.supervisor.keep_failed_workspaces.unwrap_or(0),
        failed_workspaces_max_age_days: raw.supervisor.failed_workspaces_max_age_days,
        failed_workspaces_max_bytes: raw
            .supervisor
            .failed_workspaces_max_mb
            .map(|mb| mb.saturating_mul(1024 * 1024)),
        keep_job_logs: raw.supervisor.keep_job_logs.unwrap_or(100),
        job_logs_max_age_days: raw.supervisor.job_logs_max_age_days,
        job_logs_max_bytes: raw
            .supervisor
            .job_logs_max_mb
            .map(|mb| mb.saturating_mul(1024 * 1024)),
        job_history_days: raw.supervisor.job_history_days.unwrap_or(365),
        event_history_days: raw.supervisor.event_history_days.unwrap_or(7),
        service_log_max_bytes: raw
            .supervisor
            .service_log_max_mb
            .unwrap_or(10)
            .saturating_mul(1024 * 1024),
        service_log_backups: raw.supervisor.service_log_backups.unwrap_or(3),
        poll_interval_s: raw.supervisor.poll_interval_s.unwrap_or(5),
        docker_cache_max_age_days: raw.supervisor.docker_cache_max_age_days.unwrap_or(30),
        build_cache_max_gb: raw.supervisor.build_cache_max_gb.unwrap_or(25),
        min_available_memory_gb: raw.supervisor.min_available_memory_gb.unwrap_or(0),
        dockerd_stall_s: raw.supervisor.dockerd_stall_s.unwrap_or(120),
        lease_slice: raw.supervisor.lease_slice,
        data_dir,
        auth_source: raw.auth.source.unwrap_or_else(|| "gh".into()),
        python_versions,
        node_version: raw.toolchains.node.unwrap_or_else(|| "24.14.0".into()),
        rust_toolchains,
        cargo_tools,
        repos,
        monitors: raw.monitors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn write_config(dir: &TempDir, body: &str) -> PathBuf {
        let path = dir.path().join("config.toml");
        std::fs::write(&path, body).unwrap();
        path
    }

    fn toml_path(path: &Path) -> String {
        path.to_string_lossy().replace('\\', "/")
    }

    #[test]
    fn loads_defaults_and_repo_overrides() {
        let dir = TempDir::new("config-merge");
        let data_dir = dir.path().join("data");
        let path = write_config(
            &dir,
            &format!(
                r#"
[supervisor]
dashboard_port = 5000
max_total_runners = 7
data_dir = "{}"
keep_failed_workspaces = 4
failed_workspaces_max_age_days = 14
failed_workspaces_max_mb = 2048
keep_job_logs = 25
job_logs_max_age_days = 30
job_logs_max_mb = 512
job_history_days = 180
event_history_days = 5
service_log_max_mb = 8
service_log_backups = 4
poll_interval_s = 12

[auth]
source = "env:TEST_TOKEN"

[toolchains]
python = "3.12"
node = "22"
rust = ["1.97.1", "1.97.0"]
cargo_tools = ["cargo-nextest --version 0.9.151", "sqlx-cli --no-default-features --features postgres"]

[defaults]
runtime = "apple-container"
labels = ["self-hosted", "arm64"]
image = "runner:default"
reserved = 1
warm = 2
warm_for_min = 45
max = 3
job_timeout_min = 45
caffeinate = false
registry_mirror = "http://mirror"

[[repos]]
repo = "owner/first"

[[repos]]
repo = "owner/second"
runtime = "docker"
reserved = 2
image = "runner:custom"
"#,
                toml_path(&data_dir)
            ),
        );

        let config = load(&path).unwrap();
        assert_eq!(config.dashboard_port, 5000);
        assert_eq!(config.max_total_runners, 7);
        assert_eq!(config.keep_failed_workspaces, 4);
        assert_eq!(config.failed_workspaces_max_age_days, Some(14));
        assert_eq!(config.failed_workspaces_max_bytes, Some(2048 * 1024 * 1024));
        assert_eq!(config.keep_job_logs, 25);
        assert_eq!(config.job_logs_max_age_days, Some(30));
        assert_eq!(config.job_logs_max_bytes, Some(512 * 1024 * 1024));
        assert_eq!(config.job_history_days, 180);
        assert_eq!(config.event_history_days, 5);
        assert_eq!(config.service_log_max_bytes, 8 * 1024 * 1024);
        assert_eq!(config.service_log_backups, 4);
        assert_eq!(config.poll_interval_s, 12);
        assert_eq!(config.docker_cache_max_age_days, 30);
        assert_eq!(config.auth_source, "env:TEST_TOKEN");
        assert_eq!(config.python_versions, ["3.12"]);
        assert_eq!(config.node_version, "22");
        assert_eq!(config.rust_toolchains, ["1.97.1", "1.97.0"]);
        assert_eq!(
            config.cargo_tools,
            [
                "cargo-nextest --version 0.9.151",
                "sqlx-cli --no-default-features --features postgres"
            ]
        );
        assert!(data_dir.is_dir());

        let first = &config.repos[0];
        assert_eq!(first.runtime, RuntimeKind::AppleContainer);
        assert_eq!(first.labels, ["self-hosted", "arm64"]);
        assert_eq!(first.image, "runner:default");
        assert_eq!(first.reserved, 1);
        assert_eq!(first.warm, 2);
        assert_eq!(first.warm_for_min, 45);
        assert_eq!(first.max, 3);
        assert_eq!(first.job_timeout_min, 45);
        assert!(!first.caffeinate);
        assert_eq!(first.registry_mirror.as_deref(), Some("http://mirror"));
        assert!(!first.docker_layer_cache);

        let second = &config.repos[1];
        assert_eq!(second.runtime, RuntimeKind::Docker);
        assert_eq!(second.reserved, 2);
        assert_eq!(second.max, 3);
        assert_eq!(second.image, "runner:custom");
    }

    #[test]
    fn supplies_documented_defaults() {
        let dir = TempDir::new("config-defaults");
        let data_dir = dir.path().join("data");
        let path = write_config(
            &dir,
            &format!(
                "[supervisor]\ndata_dir = \"{}\"\n[[repos]]\nrepo = \"owner/project\"\n",
                toml_path(&data_dir)
            ),
        );

        let config = load(&path).unwrap();
        assert_eq!(config.dashboard_port, 4123);
        assert_eq!(config.max_total_runners, 4);
        assert_eq!(config.keep_failed_workspaces, 0);
        assert_eq!(config.failed_workspaces_max_age_days, None);
        assert_eq!(config.failed_workspaces_max_bytes, None);
        assert_eq!(config.keep_job_logs, 100);
        assert_eq!(config.job_logs_max_age_days, None);
        assert_eq!(config.job_logs_max_bytes, None);
        assert_eq!(config.job_history_days, 365);
        assert_eq!(config.event_history_days, 7);
        assert_eq!(config.service_log_max_bytes, 10 * 1024 * 1024);
        assert_eq!(config.service_log_backups, 3);
        assert_eq!(config.docker_cache_max_age_days, 30);
        assert_eq!(config.rust_toolchains, ["stable"]);
        assert!(config.cargo_tools.is_empty());
        assert_eq!(config.repos[0].labels, ["self-hosted", "linux", "x64"]);
        assert_eq!(config.repos[0].reserved, 0);
        assert_eq!(config.repos[0].warm, 1);
        assert_eq!(config.repos[0].warm_for_min, 30);
        assert_eq!(config.repos[0].max, 2);
    }

    #[test]
    fn rejects_max_below_warm() {
        let dir = TempDir::new("config-warm");
        let path = write_config(
            &dir,
            "[[repos]]\nrepo = \"owner/project\"\nwarm = 3\nmax = 2\n",
        );
        assert!(load(&path)
            .unwrap_err()
            .to_string()
            .contains("max (2) must be >= warm (3)"));
    }

    #[test]
    fn rejects_repo_without_owner() {
        let dir = TempDir::new("config-repo-name");
        let path = write_config(&dir, "[[repos]]\nrepo = \"project\"\n");
        assert!(load(&path)
            .unwrap_err()
            .to_string()
            .contains("needs repo = \"owner/name\""));
    }

    #[test]
    fn rejects_max_below_reserved() {
        let dir = TempDir::new("config-max");
        let path = write_config(
            &dir,
            "[[repos]]\nrepo = \"owner/project\"\nreserved = 3\nmax = 2\n",
        );
        assert!(load(&path)
            .unwrap_err()
            .to_string()
            .contains("max (2) must be >= reserved (3)"));
    }

    #[test]
    fn python_takes_one_version_or_a_list() {
        let dir = TempDir::new("config-python-list");
        let path = write_config(
            &dir,
            "[toolchains]\npython = [\"3.13.1\", \"3.14.10\"]\n[[repos]]\nrepo = \"owner/project\"\n",
        );
        let config = load(&path).unwrap();
        assert_eq!(config.python_versions, ["3.13.1", "3.14.10"]);
    }

    #[test]
    fn rejects_cargo_tool_with_separator() {
        let dir = TempDir::new("config-cargo-tools");
        let path = write_config(
            &dir,
            "[toolchains]\ncargo_tools = [\"cargo-nextest; cargo-audit\"]\n[[repos]]\nrepo = \"owner/project\"\n",
        );
        assert!(load(&path)
            .unwrap_err()
            .to_string()
            .contains("toolchains.cargo_tools: invalid entry"));
    }

    #[test]
    fn rejects_empty_repo_list() {
        let dir = TempDir::new("config-empty");
        let path = write_config(&dir, "[supervisor]\ndashboard_port = 5000\n");
        assert!(load(&path)
            .unwrap_err()
            .to_string()
            .contains("no [[repos]] configured"));
    }

    #[test]
    fn loads_and_validates_monitors() {
        let dir = TempDir::new("config-monitors");
        let data_dir = dir.path().join("data");
        let path = write_config(
            &dir,
            &format!(
                r#"
[supervisor]
data_dir = "{}"

[[repos]]
repo = "owner/project"

[[monitors]]
name = "slow or stuck"
repo = "owner/project"
workflow = "CI"
duration_min = 15
consecutive_failures = 2
oom = true
log_pattern = "(?i)deadlock"
retain_workspace = true
"#,
                toml_path(&data_dir)
            ),
        );

        let config = load(&path).unwrap();
        assert_eq!(config.monitors.len(), 1);
        assert_eq!(config.monitors[0].duration_min, Some(15));
        assert!(config.monitors[0].retain_workspace);

        let invalid = write_config(
            &dir,
            "[[repos]]\nrepo = \"owner/project\"\n[[monitors]]\nname = \"bad\"\nlog_pattern = \"[\"\n",
        );
        assert!(load(&invalid)
            .unwrap_err()
            .to_string()
            .contains("invalid log_pattern"));
    }

    #[test]
    fn inner_docker_is_in_memory_by_default_and_must_fit_the_memory_cap() {
        let dir = TempDir::new("config-tmpfs");
        let path = dir.path().join("config.toml");
        let write = |body: &str| {
            std::fs::write(
                &path,
                format!(
                    "[supervisor]\ndata_dir = \"{}\"\n{body}",
                    toml_path(dir.path())
                ),
            )
            .unwrap()
        };
        write("[[repos]]\nrepo = \"o/docker\"\n[[repos]]\nrepo = \"o/off\"\ndocker_tmpfs_gb = 0\n[[repos]]\nrepo = \"o/mac\"\nruntime = \"apple-container\"\n");
        let config = load(&path).unwrap();
        assert_eq!(config.repos[0].docker_tmpfs_gb, 4);
        assert_eq!(config.repos[1].docker_tmpfs_gb, 0);
        assert_eq!(config.repos[2].docker_tmpfs_gb, 0);

        write("[defaults]\nmemory_gb = 4\n[[repos]]\nrepo = \"o/small\"\n");
        let error = load(&path).unwrap_err().to_string();
        assert!(
            error.contains("docker_tmpfs_gb (4) must be below memory_gb (4)"),
            "{error}"
        );
    }

    #[test]
    fn docker_layer_cache_is_opt_in_and_docker_only() {
        let dir = TempDir::new("config-docker-cache");
        let data_dir = dir.path().join("data");
        let docker = write_config(
            &dir,
            &format!(
                "[supervisor]\ndata_dir = \"{}\"\ndocker_cache_max_age_days = 14\n[[repos]]\nrepo = \"owner/project\"\ndocker_layer_cache = true\n",
                toml_path(&data_dir)
            ),
        );
        let config = load(&docker).unwrap();
        assert!(config.repos[0].docker_layer_cache);
        assert_eq!(config.docker_cache_max_age_days, 14);
        assert_eq!(config.build_cache_max_gb, 25);

        let apple = write_config(
            &dir,
            "[[repos]]\nrepo = \"owner/project\"\nruntime = \"apple-container\"\ndocker_layer_cache = true\n",
        );
        assert!(load(&apple)
            .unwrap_err()
            .to_string()
            .contains("requires runtime = \"docker\""));
    }

    #[test]
    fn repo_slug_is_stable() {
        let repo = RepoConfig {
            repo: "owner/project".into(),
            runtime: RuntimeKind::Docker,
            labels: vec![],
            image: String::new(),
            reserved: 0,
            warm: 1,
            warm_for_min: 30,
            max: 1,
            job_timeout_min: 1,
            caffeinate: false,
            registry_mirror: None,
            docker_layer_cache: false,
            cpus: None,
            memory_gb: None,
            gpu: false,
            docker_tmpfs_gb: 0,
        };
        assert_eq!(repo.slug(), "owner-project");
    }

    #[test]
    fn test_config_paths_are_valid_toml_on_windows() {
        assert_eq!(
            toml_path(Path::new(r"C:\Users\runner\homerunner")),
            "C:/Users/runner/homerunner"
        );
    }
}

#[cfg(test)]
mod resource_limit_tests {
    use super::*;
    use crate::test_support::TempDir;

    fn load_body(dir: &TempDir, body: &str) -> Result<Config> {
        let path = dir.path().join("config.toml");
        let data_dir = dir.path().join("data").to_string_lossy().replace('\\', "/");
        std::fs::write(
            &path,
            format!("[supervisor]\ndata_dir = \"{data_dir}\"\n{body}"),
        )
        .unwrap();
        load(&path)
    }

    #[test]
    fn limits_default_off_and_repos_override_defaults() {
        let dir = TempDir::new("config-limits");
        let config = load_body(
            &dir,
            "min_available_memory_gb = 12\n[defaults]\ncpus = 8\nmemory_gb = 12\n\
             [[repos]]\nrepo = \"o/heavy\"\ncpus = 16.5\nmemory_gb = 24\n[[repos]]\nrepo = \"o/light\"\n",
        )
        .unwrap();
        assert_eq!(config.min_available_memory_gb, 12);
        assert_eq!(config.repos[0].cpus, Some(16.5));
        assert_eq!(config.repos[0].memory_gb, Some(24));
        assert_eq!(config.repos[1].cpus, Some(8.0));
        assert_eq!(config.repos[1].memory_gb, Some(12));

        let plain = load_body(&dir, "[[repos]]\nrepo = \"o/p\"\n").unwrap();
        assert_eq!(plain.min_available_memory_gb, 0);
        assert_eq!(plain.dockerd_stall_s, 120);
        assert_eq!(plain.repos[0].cpus, None);
        assert_eq!(plain.repos[0].memory_gb, None);
    }

    #[test]
    fn rejects_zero_limits() {
        let dir = TempDir::new("config-limits-bad");
        let err = load_body(&dir, "[[repos]]\nrepo = \"o/p\"\ncpus = 0\n").unwrap_err();
        assert!(err.to_string().contains("cpus must be greater than 0"));
        let err = load_body(&dir, "[[repos]]\nrepo = \"o/p\"\nmemory_gb = 0\n").unwrap_err();
        assert!(err.to_string().contains("memory_gb must be at least 1"));
    }

    #[test]
    fn gpu_defaults_off_and_needs_docker() {
        let dir = TempDir::new("config-gpu");
        let config = load_body(
            &dir,
            "[[repos]]\nrepo = \"o/gpu\"\ngpu = true\n[[repos]]\nrepo = \"o/plain\"\n",
        )
        .unwrap();
        assert!(config.repos[0].gpu);
        assert!(!config.repos[1].gpu);

        let err = load_body(
            &dir,
            "[[repos]]\nrepo = \"o/p\"\nruntime = \"apple-container\"\ngpu = true\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("gpu currently requires runtime"));
    }
}
