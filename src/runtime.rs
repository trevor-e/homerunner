//! Container runtimes. Runners are tagged with labels so any homerunner
//! process can re-discover its containers after a crash. Only concurrency-safe
//! caches are shared as named volumes (uv cache and pnpm store are
//! content-addressed) — never a shared RUNNER_TOOL_CACHE, which races when
//! concurrent setup-* actions populate it.

use crate::config::RuntimeKind;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, Semaphore};

/// Container creates and removals still in flight, by id: what and since when. When the disk stalls, dockerd blocks in them
/// for many minutes; the oldest one's age is how the scheduler notices.
static IN_FLIGHT: LazyLock<Mutex<HashMap<u64, (String, Instant)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_OP: AtomicU64 = AtomicU64::new(0);

/// Removals go one at a time. Each unlinks a whole container's writable layer (a
/// checkout, node_modules, tool caches); several at once, as when a burst of jobs
/// ends together, queue the disk's writeback behind them and stall everything else
/// on it, dockerd's own creates included. (Workspace commits stay outside this and
/// the stall check: they are rare, skipped while the disk is busy, and can rightly
/// take minutes.)
static TEARDOWN: Semaphore = Semaphore::const_new(1);

/// One `docker rm` attempt's limit. A stalled dockerd keeps working on the removal
/// after the CLI gives up; the next attempt finds it done or still in progress.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(180);
const REMOVE_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(30), Duration::from_secs(90)];

struct InFlight(u64);

impl InFlight {
    fn start(what: String) -> Self {
        let id = NEXT_OP.fetch_add(1, Ordering::Relaxed);
        IN_FLIGHT.lock().unwrap().insert(id, (what, Instant::now()));
        Self(id)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT.lock().unwrap().remove(&self.0);
    }
}

/// The longest-running runtime operation still in flight: (what, for how long).
pub fn oldest_in_flight() -> Option<(String, Duration)> {
    IN_FLIGHT
        .lock()
        .unwrap()
        .values()
        .min_by_key(|(_, since)| *since)
        .map(|(what, since)| (what.clone(), since.elapsed()))
}

pub const MANAGED_LABEL: &str = "homerunner.managed";
pub const REPO_LABEL: &str = "homerunner.repo";
pub const RUNNER_LABEL: &str = "homerunner.runner";
pub const CACHE_LABEL: &str = "homerunner.cache";
pub const CACHE_SLOT_LABEL: &str = "homerunner.cache-slot";

pub const CACHE_VOLUMES: &[(&str, &str)] = &[
    ("homerunner-home-cache", "/home/runner/.cache"),
    (
        "homerunner-pnpm-store",
        "/home/runner/.local/share/pnpm/store",
    ),
];

#[derive(Debug, Clone)]
pub struct ManagedContainer {
    pub container_id: String,
    pub runner_name: String,
    pub repo: String,
    pub running: bool,
    pub docker_cache_slot: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptImage {
    pub tag: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerCacheVolume {
    pub name: String,
    pub repo: String,
    pub slot: u32,
    pub in_use: bool,
}

pub struct SpawnSpec<'a> {
    pub runner_name: &'a str,
    pub repo: &'a str,
    pub image: &'a str,
    pub jit_config: &'a str,
    pub registry_mirror: Option<&'a str>,
    pub docker_cache_volume: Option<&'a str>,
    pub docker_cache_slot: Option<u32>,
    pub build_cache_max_gb: u64,
    pub cpus: Option<f64>,
    pub memory_gb: Option<u64>,
    pub gpu: bool,
    /// The inner Docker's data on a tmpfs of this many GiB instead of on disk (0 = disk).
    pub docker_tmpfs_gb: u64,
}

/// Where the slot's volume is mounted when the inner Docker's data is on a tmpfs. With
/// it on disk, the volume is the inner Docker's /var/lib/docker itself.
pub const SLOT_DIR: &str = "/var/lib/homerunner-slot";

pub async fn run(argv: &[&str]) -> Result<String> {
    let out = Command::new(argv[0])
        .args(&argv[1..])
        .output()
        .await
        .with_context(|| format!("failed to exec {}", argv[0]))?;
    if !out.status.success() {
        bail!(
            "{} failed: {}",
            argv[..argv.len().min(3)].join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Docker takes only cgroup v1 shares. The inverse of how runc turns them into a
/// cgroup v2 weight (1024 -> 100): log10(weight) = (l^2 + 125 l) / 612 - 7/34, l = log2(shares).
fn cpu_shares_for_weight(weight: u32) -> u64 {
    let target = 612.0 * (f64::from(weight.clamp(1, 10_000)).log10() + 7.0 / 34.0);
    let l = (-125.0 + (125.0f64.powi(2) + 4.0 * target).sqrt()) / 2.0;
    (l.exp2().round() as u64).clamp(2, 262_144)
}

/// "1.5GiB", "512MiB", "3.2MB" -> bytes (docker stats human units).
fn parse_mem_bytes(s: &str) -> u64 {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let value: f64 = s[..split].parse().unwrap_or(0.0);
    let mult = match s[split..].trim() {
        "KiB" | "kB" | "KB" => 1024.0,
        "MiB" | "MB" => 1024.0 * 1024.0,
        "GiB" | "GB" => 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    (value * mult) as u64
}

async fn remove_once(argv: &[&str]) -> Result<()> {
    let output = Command::new(argv[0])
        .args(&argv[1..])
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(REMOVE_TIMEOUT, output).await {
        Ok(out) => out.with_context(|| format!("failed to exec {}", argv[0]))?,
        Err(_) => bail!(
            "{} {} timed out after {}s",
            argv[0],
            argv[1],
            REMOVE_TIMEOUT.as_secs()
        ),
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Each runtime's own wording for a container that is already gone.
    let gone = match argv[0] {
        "docker" => stderr.contains("No such container"),
        _ => stderr.contains("not found"),
    };
    if out.status.success() || gone {
        return Ok(());
    }
    bail!("{} {} failed: {}", argv[0], argv[1], stderr.trim())
}

async fn run_unchecked(argv: &[&str]) {
    let _ = Command::new(argv[0]).args(&argv[1..]).output().await;
}

/// Follow a container's stdout/stderr; lines arrive on the channel, the
/// process is killed when the receiver drops.
fn stream_logs(mut cmd: Command) -> Result<mpsc::Receiver<String>> {
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child: Child = cmd.spawn().context("failed to spawn log follower")?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel::<String>(256);
    let tx2 = tx.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx.send(line).await.is_err() {
                break;
            }
        }
        drop(child); // kill_on_drop reaps the follower once both streams end
    });
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx2.send(line).await.is_err() {
                break;
            }
        }
    });
    Ok(rx)
}

impl RuntimeKind {
    pub async fn available(self) -> Option<String> {
        match self {
            RuntimeKind::Docker => {
                match run(&["docker", "info", "--format", "{{.ServerVersion}}"]).await {
                    Ok(_) => None,
                    Err(e) => Some(format!("docker daemon unreachable: {e}")),
                }
            }
            RuntimeKind::AppleContainer => {
                if std::env::consts::ARCH != "aarch64" {
                    return Some("apple/container requires an Apple Silicon Mac".into());
                }
                match run(&["container", "system", "status"]).await {
                    Ok(_) => None,
                    Err(e) => Some(format!(
                        "container system not running (`container system start`): {e}"
                    )),
                }
            }
        }
    }

    fn cli(self) -> &'static str {
        match self {
            RuntimeKind::Docker => "docker",
            RuntimeKind::AppleContainer => "container",
        }
    }

    pub async fn spawn(self, spec: &SpawnSpec<'_>) -> Result<String> {
        let argv = self.spawn_argv(spec);
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        // No timeout: a create the CLI gave up on can still finish inside dockerd and
        // start a runner with a live JIT config that nothing here tracks.
        let _op = InFlight::start(format!("create {}", spec.runner_name));
        Ok(run(&refs).await?.trim().to_string())
    }

    fn spawn_argv(self, spec: &SpawnSpec<'_>) -> Vec<String> {
        let managed = format!("{MANAGED_LABEL}=true");
        let repo = format!("{REPO_LABEL}={}", spec.repo);
        let runner = format!("{RUNNER_LABEL}={}", spec.runner_name);
        let jit = format!("HOMERUNNER_JIT_CONFIG={}", spec.jit_config);

        let mut argv: Vec<String> = vec![self.cli().into(), "run".into(), "-d".into()];
        match self {
            RuntimeKind::Docker => {
                argv.push("--privileged".into());
                // The job and its service containers (inner Docker) share these.
                if let Some(cpus) = spec.cpus {
                    argv.extend(["--cpus".into(), cpus.to_string()]);
                }
                if let Some(gb) = spec.memory_gb {
                    argv.extend(["--memory".into(), format!("{gb}g")]);
                }
                // The entrypoint adds `runner` to the render nodes' groups.
                if spec.gpu && std::path::Path::new("/dev/dri").is_dir() {
                    argv.extend(["--device".into(), "/dev/dri".into()]);
                    argv.extend(["-e".into(), "HOMERUNNER_GPU=1".into()]);
                }
            }
            // apple/container VMs default to 1GB RAM — far too small for CI.
            RuntimeKind::AppleContainer => {
                argv.extend(["--cpus".into(), "4".into(), "--memory".into(), "6g".into()])
            }
        }
        argv.extend(["--name".into(), spec.runner_name.into()]);
        for label in [&managed, &repo, &runner] {
            argv.extend(["--label".into(), label.clone()]);
        }
        if let Some(slot) = spec.docker_cache_slot {
            argv.extend(["--label".into(), format!("{CACHE_SLOT_LABEL}={slot}")]);
            // The entrypoint keeps a build cache (HOMERUNNER_BUILD_CACHE) in the slot's volume.
            argv.extend(["-e".into(), format!("HOMERUNNER_CACHE_SLOT={slot}")]);
            argv.extend([
                "-e".into(),
                format!("HOMERUNNER_BUILD_CACHE_MAX_GB={}", spec.build_cache_max_gb),
            ]);
        }
        argv.extend(["-e".into(), jit]);
        if let Some(mirror) = spec.registry_mirror {
            argv.extend(["-e".into(), format!("REGISTRY_MIRROR={mirror}")]);
        }
        for (volume, mount) in CACHE_VOLUMES {
            argv.extend(["-v".into(), format!("{volume}:{mount}")]);
        }
        let in_memory = self == RuntimeKind::Docker && spec.docker_tmpfs_gb > 0;
        if in_memory {
            // Service containers are created and removed on every job. On disk each
            // create and remove waits on a filesystem sync, which takes minutes while
            // builds keep the disk busy; in memory it takes seconds. Images come
            // from the registry mirror each job. The pages count against --memory.
            argv.extend([
                "--tmpfs".into(),
                format!(
                    "/var/lib/docker:rw,exec,dev,suid,size={}g",
                    spec.docker_tmpfs_gb
                ),
            ]);
        }
        if let Some(volume) = spec.docker_cache_volume {
            let target = if in_memory {
                SLOT_DIR
            } else {
                "/var/lib/docker"
            };
            argv.extend([
                "--mount".into(),
                format!("type=volume,source={volume},target={target}"),
                "-e".into(),
                format!("HOMERUNNER_SLOT_DIR={target}"),
            ]);
        }
        argv.push(spec.image.into());
        argv
    }

    pub async fn wait(self, container_id: &str) -> i64 {
        match self {
            RuntimeKind::Docker => match run(&["docker", "wait", container_id]).await {
                Ok(out) => out.trim().parse().unwrap_or(-1),
                Err(_) => -1,
            },
            RuntimeKind::AppleContainer => {
                // `container` has no `wait`; poll inspect until the VM stops.
                loop {
                    match run(&["container", "inspect", container_id]).await {
                        Ok(out) => {
                            let v: Value = serde_json::from_str(&out).unwrap_or(Value::Null);
                            let info = v.get(0).cloned().unwrap_or(v);
                            if info["status"].as_str() != Some("running") {
                                return info["exitCode"].as_i64().unwrap_or(-1);
                            }
                        }
                        Err(_) => return -1,
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        }
    }

    pub fn logs(self, container_id: &str) -> Result<mpsc::Receiver<String>> {
        let mut cmd = Command::new(self.cli());
        cmd.args(["logs", "-f", container_id]);
        stream_logs(cmd)
    }

    pub async fn list_managed(self) -> Result<Vec<ManagedContainer>> {
        match self {
            RuntimeKind::Docker => {
                let out = run(&[
                    "docker",
                    "ps",
                    "-a",
                    "--filter",
                    &format!("label={MANAGED_LABEL}=true"),
                    "--format",
                    "{{json .}}",
                ])
                .await?;
                let mut containers = Vec::new();
                for line in out.lines() {
                    let row: Value = serde_json::from_str(line)?;
                    let id = row["ID"].as_str().unwrap_or_default().to_string();
                    let inspect_out =
                        run(&["docker", "inspect", "--format", "{{json .}}", &id]).await?;
                    let inspect: Value = serde_json::from_str(inspect_out.trim())?;
                    let labels = &inspect["Config"]["Labels"];
                    containers.push(ManagedContainer {
                        container_id: id,
                        runner_name: labels[RUNNER_LABEL].as_str().unwrap_or_default().into(),
                        repo: labels[REPO_LABEL].as_str().unwrap_or_default().into(),
                        running: inspect["State"]["Running"].as_bool().unwrap_or(false),
                        docker_cache_slot: labels[CACHE_SLOT_LABEL]
                            .as_str()
                            .and_then(|value| value.parse().ok()),
                    });
                }
                Ok(containers)
            }
            RuntimeKind::AppleContainer => {
                let out = run(&["container", "ls", "-a", "--format", "json"]).await?;
                let rows: Vec<Value> = serde_json::from_str(&out).unwrap_or_default();
                Ok(rows
                    .iter()
                    .filter(|row| row["labels"][MANAGED_LABEL].as_str() == Some("true"))
                    .map(|row| ManagedContainer {
                        container_id: row["id"].as_str().unwrap_or_default().into(),
                        runner_name: row["labels"][RUNNER_LABEL]
                            .as_str()
                            .unwrap_or_default()
                            .into(),
                        repo: row["labels"][REPO_LABEL]
                            .as_str()
                            .unwrap_or_default()
                            .into(),
                        running: row["status"].as_str() == Some("running"),
                        docker_cache_slot: None,
                    })
                    .collect())
            }
        }
    }

    /// One-shot CPU/memory sample for the given containers, keyed by name.
    /// Values: (cpu_percent, mem_bytes). Best-effort — errors return empty.
    pub async fn stats(self, names: &[String]) -> std::collections::HashMap<String, (f64, u64)> {
        let mut out = std::collections::HashMap::new();
        if names.is_empty() || self != RuntimeKind::Docker {
            return out; // `container stats` shape unverified on apple/container
        }
        let mut argv: Vec<&str> = vec!["docker", "stats", "--no-stream", "--format", "{{json .}}"];
        argv.extend(names.iter().map(String::as_str));
        let Ok(text) = run(&argv).await else {
            return out;
        };
        for line in text.lines() {
            let Ok(row) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let name = row["Name"].as_str().unwrap_or_default().to_string();
            let cpu = row["CPUPerc"]
                .as_str()
                .and_then(|s| s.trim_end_matches('%').parse::<f64>().ok())
                .unwrap_or(0.0);
            let mem = row["MemUsage"]
                .as_str()
                .and_then(|s| s.split('/').next())
                .map(parse_mem_bytes)
                .unwrap_or(0);
            out.insert(name, (cpu, mem));
        }
        out
    }

    /// Whether the kernel OOM-killed the container (docker only).
    pub async fn oom_killed(self, container_id: &str) -> bool {
        if self != RuntimeKind::Docker {
            return false;
        }
        run(&[
            "docker",
            "inspect",
            "--format",
            "{{.State.OOMKilled}}",
            container_id,
        ])
        .await
        .map(|s| s.trim() == "true")
        .unwrap_or(false)
    }

    /// Copy a path out of a (possibly exited) container to the host.
    pub async fn copy_out(self, container_id: &str, src: &str, dest: &str) -> Result<()> {
        // `container cp` is unverified on apple/container — see docs/arm64-verification.md.
        run(&[self.cli(), "cp", &format!("{container_id}:{src}"), dest]).await?;
        Ok(())
    }

    /// Freeze an exited container's filesystem (workspace included) as an
    /// image for post-mortem `homerunner exec`.
    pub async fn commit_image(self, container_id: &str, tag: &str) -> Result<()> {
        match self {
            RuntimeKind::Docker => {
                run(&[
                    "docker",
                    "commit",
                    "-c",
                    "LABEL homerunner.kept=true",
                    "-c",
                    r#"ENTRYPOINT ["/bin/bash"]"#,
                    container_id,
                    tag,
                ])
                .await?;
                Ok(())
            }
            // No commit equivalent confirmed for apple/container yet.
            RuntimeKind::AppleContainer => {
                bail!("kept workspaces not supported on apple-container yet")
            }
        }
    }

    pub async fn list_kept_images(self) -> Result<Vec<KeptImage>> {
        if self != RuntimeKind::Docker {
            return Ok(Vec::new());
        }
        let tags = run(&[
            "docker",
            "image",
            "ls",
            "--filter",
            "label=homerunner.kept=true",
            "--format",
            "{{.Repository}}:{{.Tag}}",
        ])
        .await?;
        let mut images = Vec::new();
        for tag in tags.lines().filter(|tag| !tag.ends_with(":<none>")) {
            let inspected = run(&["docker", "image", "inspect", tag]).await?;
            let rows: Value = serde_json::from_str(&inspected)?;
            let size_bytes = rows
                .get(0)
                .and_then(|row| row["Size"].as_u64())
                .unwrap_or(0);
            images.push(KeptImage {
                tag: tag.to_string(),
                size_bytes,
            });
        }
        Ok(images)
    }

    pub async fn remove_image(self, tag: &str) -> Result<()> {
        run(&[self.cli(), "rmi", "-f", tag]).await?;
        Ok(())
    }

    pub async fn ensure_docker_cache_volume(self, name: &str, repo: &str, slot: u32) -> Result<()> {
        anyhow::ensure!(
            self == RuntimeKind::Docker,
            "Docker cache requires Docker runtime"
        );
        if let Ok(output) = run(&["docker", "volume", "inspect", name]).await {
            let rows: Value = serde_json::from_str(&output)?;
            let volume = rows.get(0).context("Docker returned no volume details")?;
            anyhow::ensure!(
                volume["Labels"][CACHE_LABEL].as_str() == Some("true")
                    && volume["Labels"][REPO_LABEL].as_str() == Some(repo)
                    && volume["Labels"][CACHE_SLOT_LABEL]
                        .as_str()
                        .is_some_and(|value| value == slot.to_string()),
                "refusing to reuse volume {name}: ownership labels do not match {repo} slot {slot}"
            );
            return Ok(());
        }
        let cache = format!("{CACHE_LABEL}=true");
        let repo_label = format!("{REPO_LABEL}={repo}");
        let slot_label = format!("{CACHE_SLOT_LABEL}={slot}");
        run(&[
            "docker",
            "volume",
            "create",
            "--label",
            &cache,
            "--label",
            &repo_label,
            "--label",
            &slot_label,
            name,
        ])
        .await?;
        Ok(())
    }

    pub async fn list_docker_cache_volumes(self) -> Result<Vec<DockerCacheVolume>> {
        if self != RuntimeKind::Docker {
            return Ok(Vec::new());
        }
        let names = run(&[
            "docker",
            "volume",
            "ls",
            "--filter",
            &format!("label={CACHE_LABEL}=true"),
            "--format",
            "{{.Name}}",
        ])
        .await?;
        let mut volumes = Vec::new();
        for name in names.lines().filter(|name| !name.is_empty()) {
            let inspected = run(&["docker", "volume", "inspect", name]).await?;
            let rows: Value = serde_json::from_str(&inspected)?;
            let Some(volume) = rows.get(0) else {
                continue;
            };
            let Some(repo) = volume["Labels"][REPO_LABEL].as_str() else {
                continue;
            };
            let Some(slot) = volume["Labels"][CACHE_SLOT_LABEL]
                .as_str()
                .and_then(|value| value.parse().ok())
            else {
                continue;
            };
            let attached =
                run(&["docker", "ps", "-aq", "--filter", &format!("volume={name}")]).await?;
            volumes.push(DockerCacheVolume {
                name: name.into(),
                repo: repo.into(),
                slot,
                in_use: !attached.trim().is_empty(),
            });
        }
        Ok(volumes)
    }

    pub async fn remove_docker_cache_volume(self, name: &str) -> Result<()> {
        anyhow::ensure!(
            self == RuntimeKind::Docker,
            "Docker cache requires Docker runtime"
        );
        run(&["docker", "volume", "rm", name]).await?;
        Ok(())
    }

    /// Change a running container's cgroup CPU weight (1-10000, the default is 100).
    pub async fn set_cpu_weight(self, container_id: &str, weight: u32) -> Result<()> {
        if self != RuntimeKind::Docker {
            return Ok(());
        }
        let shares = cpu_shares_for_weight(weight).to_string();
        run(&["docker", "update", "--cpu-shares", &shares, container_id]).await?;
        Ok(())
    }

    pub async fn kill(self, container_id: &str) {
        run_unchecked(&[self.cli(), "kill", container_id]).await;
    }

    /// Remove a container, one removal at a time (TEARDOWN), each attempt bounded by
    /// REMOVE_TIMEOUT and retried after REMOVE_RETRY_DELAYS. A container that is
    /// already gone counts as removed.
    pub async fn remove(self, container_id: &str) -> Result<()> {
        let argv: &[&str] = match self {
            // -v: drop the anonymous /var/lib/docker volume from the inner daemon.
            RuntimeKind::Docker => &["docker", "rm", "-f", "-v", container_id],
            RuntimeKind::AppleContainer => &["container", "rm", "-f", container_id],
        };
        let mut delays = REMOVE_RETRY_DELAYS.iter();
        // One entry for the whole removal, retries included: a timed-out attempt
        // leaves dockerd still working on it, so the stall isn't over.
        let mut in_flight = None;
        loop {
            let attempt = {
                let _turn = TEARDOWN.acquire().await?;
                in_flight.get_or_insert_with(|| InFlight::start(format!("rm {container_id:.12}")));
                remove_once(argv).await
            };
            match (attempt, delays.next()) {
                (Ok(()), _) => return Ok(()),
                (Err(error), None) => return Err(error),
                (Err(_), Some(delay)) => tokio::time::sleep(*delay).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_shares_land_on_the_wanted_weight() {
        // Measured with `docker update` on cgroup v2.
        assert_eq!(cpu_shares_for_weight(100), 1024);
        for (shares, weight) in [(2048, 174), (3072, 240)] {
            let got = cpu_shares_for_weight(weight);
            assert!(got.abs_diff(shares) * 100 < shares, "{weight}: {got}");
        }
    }

    #[test]
    fn parses_container_memory_units() {
        assert_eq!(parse_mem_bytes("0B"), 0);
        assert_eq!(parse_mem_bytes("512KiB"), 512 * 1024);
        assert_eq!(parse_mem_bytes("1.5MiB"), 1_572_864);
        assert_eq!(parse_mem_bytes("2GiB"), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_mem_bytes("3.2MB"), 3_355_443);
        assert_eq!(parse_mem_bytes(" 42 "), 42);
    }

    #[test]
    fn invalid_memory_values_are_zero() {
        assert_eq!(parse_mem_bytes("not-a-size"), 0);
        assert_eq!(parse_mem_bytes(""), 0);
    }

    fn spec(docker_tmpfs_gb: u64, volume: Option<&'static str>) -> SpawnSpec<'static> {
        SpawnSpec {
            runner_name: "hr-o-p-1",
            repo: "o/p",
            image: "homerunner-runner:local",
            jit_config: "jit",
            registry_mirror: Some("http://mirror"),
            docker_cache_volume: volume,
            docker_cache_slot: volume.map(|_| 0),
            build_cache_max_gb: 25,
            cpus: None,
            memory_gb: Some(16),
            gpu: false,
            docker_tmpfs_gb,
        }
    }

    fn arg_after<'a>(argv: &'a [String], flag: &str) -> Vec<&'a str> {
        argv.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].as_str())
            .collect()
    }

    #[test]
    fn in_memory_inner_docker_moves_the_slot_volume_aside() {
        let argv = RuntimeKind::Docker.spawn_argv(&spec(4, Some("homerunner-docker-o-p-0")));
        assert_eq!(
            arg_after(&argv, "--tmpfs"),
            ["/var/lib/docker:rw,exec,dev,suid,size=4g"]
        );
        assert_eq!(
            arg_after(&argv, "--mount"),
            ["type=volume,source=homerunner-docker-o-p-0,target=/var/lib/homerunner-slot"]
        );
        assert!(arg_after(&argv, "-e").contains(&"HOMERUNNER_SLOT_DIR=/var/lib/homerunner-slot"));
        assert_eq!(argv.last().unwrap(), "homerunner-runner:local");
    }

    #[test]
    fn in_memory_inner_docker_needs_no_slot_volume() {
        let argv = RuntimeKind::Docker.spawn_argv(&spec(4, None));
        assert_eq!(arg_after(&argv, "--tmpfs").len(), 1);
        assert!(arg_after(&argv, "--mount").is_empty());
        assert!(!argv.iter().any(|a| a.starts_with("HOMERUNNER_SLOT_DIR=")));
    }

    #[test]
    fn on_disk_inner_docker_keeps_the_slot_volume_at_var_lib_docker() {
        let argv = RuntimeKind::Docker.spawn_argv(&spec(0, Some("homerunner-docker-o-p-0")));
        assert!(arg_after(&argv, "--tmpfs").is_empty());
        assert_eq!(
            arg_after(&argv, "--mount"),
            ["type=volume,source=homerunner-docker-o-p-0,target=/var/lib/docker"]
        );
        assert!(arg_after(&argv, "-e").contains(&"HOMERUNNER_SLOT_DIR=/var/lib/docker"));
    }

    #[test]
    fn in_flight_operations_are_tracked_until_dropped() {
        let listed = || {
            IN_FLIGHT
                .lock()
                .unwrap()
                .values()
                .any(|(what, _)| what == "rm test-in-flight")
        };
        let op = InFlight::start("rm test-in-flight".into());
        assert!(listed());
        assert!(oldest_in_flight().is_some());
        drop(op);
        assert!(!listed());
    }

    #[tokio::test]
    async fn a_container_already_gone_counts_as_removed() {
        // Not `docker`, so the generic wording counts.
        let gone = ["sh", "-c", "echo 'Error: abc not found' >&2; exit 1"];
        assert!(remove_once(&gone).await.is_ok());
        assert!(remove_once(&["true"]).await.is_ok());
        let busy = ["sh", "-c", "echo 'removal already in progress' >&2; exit 1"];
        let error = remove_once(&busy).await.unwrap_err().to_string();
        assert!(error.contains("already in progress"), "{error}");
    }

    #[test]
    fn runtime_names_match_configuration_values() {
        assert_eq!(RuntimeKind::Docker.name(), "docker");
        assert_eq!(RuntimeKind::AppleContainer.name(), "apple-container");
        assert_eq!(RuntimeKind::Docker.cli(), "docker");
        assert_eq!(RuntimeKind::AppleContainer.cli(), "container");
    }
}
