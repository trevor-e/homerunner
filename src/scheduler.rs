//! Scheduler for ephemeral JIT runners. Baseline is nothing: no containers,
//! just a slow queued-jobs poll per repo. A queued job spawns a runner; once
//! a job has run, `warm` listeners stay up for `warm_for_min` (push-latency
//! pickups for the follow-up pushes that usually come next), then decay back
//! to the 24/7 `reserved` floor (default 0). Listeners are event-driven —
//! jobs reach them over the runner's own long-poll, and the supervisor reacts
//! to local container exits and log lines. A job's start and end are among those:
//! its repo is polled right after each, for the jobs queued with it and the ones
//! that were waiting on it. The poll only runs for repos that
//! can burst (max > reserved); a config where max == reserved everywhere
//! never polls at all.

use crate::config::{Config, RepoConfig};
use crate::github::GitHub;
use crate::store::Store;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

pub type LogLine = (u64, String);
pub type LogSubscription = (Vec<LogLine>, broadcast::Receiver<LogLine>);

static RUNNING_JOB_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Running job: (?<job>.+)$").unwrap());
static COMPLETED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"completed with result: (?<result>\w+)").unwrap());
/// The runner's own timestamp on a job line: `2026-12-15 06:23:07Z: Running job: ...`
/// or `2026-12-15 06:24:43Z: Job ... completed with result: ...`.
static JOB_LINE_TS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?<ts>\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2})Z: (?:Running job|Job )").unwrap()
});

/// A runner's job line can reach us late when dockerd is slow; past this, its own
/// timestamp is taken for a clock that disagrees with ours, and ignored.
const LINE_TIME_MAX_LAG_S: f64 = 3_600.0;

/// When a job line was printed: the runner's timestamp on it, else `now` (arrival).
fn line_time(line: &str, now: f64) -> f64 {
    JOB_LINE_TS_RE
        .captures(line)
        .and_then(|caps| crate::github::parse_utc(&caps["ts"]))
        .filter(|ts| *ts <= now && now - ts <= LINE_TIME_MAX_LAG_S)
        .unwrap_or(now)
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn cache_volume_name(repo: &str, slot: u32) -> String {
    // Include a stable hash so repositories whose slugs happen to collide
    // never share Docker state.
    let hash = repo.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    format!(
        "homerunner-docker-{}-{hash:016x}-{slot}",
        repo.replace('/', "-")
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerState {
    Starting,
    Listening,
    Busy,
    /// Done with GitHub: the container exited, or is being stopped, and its
    /// teardown (post-mortem capture, removal, cleanup) is under way. Holds
    /// no runner slot, so a queued job never waits behind a teardown.
    Draining,
}

impl RunnerState {
    fn name(self) -> &'static str {
        match self {
            RunnerState::Starting => "starting",
            RunnerState::Listening => "listening",
            RunnerState::Busy => "busy",
            RunnerState::Draining => "draining",
        }
    }
    fn live(self) -> bool {
        matches!(self, RunnerState::Listening | RunnerState::Busy)
    }

    fn occupies_slot(self) -> bool {
        matches!(
            self,
            RunnerState::Starting | RunnerState::Listening | RunnerState::Busy
        )
    }
}

#[derive(Debug, Clone)]
pub struct RunnerInfo {
    pub repo_cfg: RepoConfig,
    pub state: RunnerState,
    pub container_id: String,
    pub gh_runner_id: Option<i64>,
    pub created_at: f64,
    pub busy_at: Option<f64>,
    pub ran_job: bool,
    /// Marked by the watchdog just before killing an idle burst runner, so
    /// the reap path logs it as decay rather than a crash (no backoff).
    pub decaying: bool,
    pub job: Value, // {job_name, job_id, run_id, workflow, html_url, conclusion}
    pub log_tail: VecDeque<LogLine>,
    pub next_log_seq: u64,
    pub log_tx: broadcast::Sender<LogLine>,
    pub cpu_pct: f64,
    pub mem_bytes: u64,
    pub peak_mem_bytes: u64,
    pub cpu_sample_sum: f64,
    pub cpu_sample_count: u64,
    pub peak_cpu_pct: f64,
    /// Monitor names already emitted for this job, so each rule alerts once.
    pub monitor_alerts: HashSet<String>,
    /// A matched monitor can preserve the workspace even for a successful job.
    pub retain_workspace: bool,
    /// Stable per-repository cache lane. No two live runners share a lane.
    pub docker_cache_slot: Option<u32>,
    /// The container has exited, so its inner dockerd no longer uses the
    /// cache volume, even if teardown is still running.
    pub exited: bool,
    /// The CPU weight last set on the container (CPU leases).
    pub cpu_weight: Option<u32>,
    /// When the runner stopped holding a slot (container exit or preemption).
    pub draining_since: Option<f64>,
}

impl RunnerInfo {
    fn new(repo_cfg: RepoConfig, state: RunnerState, container_id: String) -> Self {
        Self {
            repo_cfg,
            state,
            container_id,
            gh_runner_id: None,
            created_at: now(),
            busy_at: None,
            ran_job: false,
            decaying: false,
            job: json!({}),
            log_tail: VecDeque::new(),
            next_log_seq: 0,
            log_tx: broadcast::channel(512).0,
            cpu_pct: 0.0,
            mem_bytes: 0,
            peak_mem_bytes: 0,
            cpu_sample_sum: 0.0,
            cpu_sample_count: 0,
            peak_cpu_pct: 0.0,
            monitor_alerts: HashSet::new(),
            retain_workspace: false,
            docker_cache_slot: None,
            exited: false,
            cpu_weight: None,
            draining_since: None,
        }
    }

    /// The job is over (the runner printed its result): an ephemeral runner
    /// only shuts down from here, which under I/O load has taken minutes, so
    /// it gives up its slot now. Its cache lane stays taken until it exits.
    fn finish_job(&mut self) -> bool {
        if self.state != RunnerState::Busy {
            return false;
        }
        self.state = RunnerState::Draining;
        self.draining_since = Some(now());
        true
    }

    /// A cache lane stays taken until the container that mounts it is gone:
    /// two inner dockerds must never share a volume.
    fn holds_cache_slot(&self) -> bool {
        self.state.occupies_slot() || (self.state == RunnerState::Draining && !self.exited)
    }

    fn push_log(&mut self, line: String) {
        self.next_log_seq += 1;
        let seq = self.next_log_seq;
        self.log_tail.push_back((seq, line.clone()));
        if self.log_tail.len() > 500 {
            self.log_tail.pop_front();
        }
        let _ = self.log_tx.send((seq, line));
    }

    pub fn subscribe_logs(&self, after_id: u64) -> LogSubscription {
        let rx = self.log_tx.subscribe();
        let replay = self
            .log_tail
            .iter()
            .filter(|(id, _)| *id > after_id)
            .cloned()
            .collect();
        (replay, rx)
    }
}

pub struct App {
    pub config: Config,
    pub github: GitHub,
    pub store: Mutex<Store>,
    pub runners: Mutex<HashMap<String, RunnerInfo>>,
    pub degraded: Mutex<HashMap<String, String>>,
    backoff: Mutex<HashMap<String, u32>>,
    /// Structured event feed: every message is a JSON object with at least
    /// {ts, kind}. The dashboard treats any message as "refetch"; agents can
    /// consume the payloads (`homerunner events --json`).
    pub change_tx: broadcast::Sender<Value>,
    caffeinate: Mutex<Option<tokio::process::Child>>,
    /// Per repo, when a job last started or finished: opens the warm window.
    last_job_at: Mutex<HashMap<String, f64>>,
    /// Reap outcomes for jobs whose id enrichment hadn't resolved yet,
    /// keyed by runner name; applied (and drained) when enrichment lands.
    pending_outcomes: Mutex<HashMap<String, Value>>,
    cleanup_lock: tokio::sync::Mutex<()>,
    /// One burst check at a time, so two never start runners for the same job.
    burst_lock: tokio::sync::Mutex<()>,
    /// Per repo, what a burst that could start nothing last logged (queued, wanted).
    held_bursts: Mutex<HashMap<String, (u32, u32)>>,
    service_log: Option<Mutex<crate::logging::RotatingLog>>,
}

impl App {
    pub fn new(
        config: Config,
        github: GitHub,
        store: Store,
        service_log: Option<crate::logging::RotatingLog>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            github,
            store: Mutex::new(store),
            runners: Mutex::new(HashMap::new()),
            degraded: Mutex::new(HashMap::new()),
            backoff: Mutex::new(HashMap::new()),
            change_tx: broadcast::channel(64).0,
            caffeinate: Mutex::new(None),
            last_job_at: Mutex::new(HashMap::new()),
            pending_outcomes: Mutex::new(HashMap::new()),
            cleanup_lock: tokio::sync::Mutex::new(()),
            burst_lock: tokio::sync::Mutex::new(()),
            held_bursts: Mutex::new(HashMap::new()),
            service_log: service_log.map(Mutex::new),
        })
    }

    /// Note job activity on a repo: (re)opens its warm window.
    fn touch_job(&self, repo: &str) {
        self.last_job_at.lock().unwrap().insert(repo.into(), now());
    }

    /// End of the repo's warm window, if one is open.
    fn warm_until(&self, rc: &RepoConfig) -> Option<f64> {
        if rc.warm <= rc.reserved || rc.warm_for_min == 0 {
            return None;
        }
        let last = *self.last_job_at.lock().unwrap().get(&rc.repo)?;
        let until = last + rc.warm_for_min as f64 * 60.0;
        (until > now()).then_some(until)
    }

    /// How many listeners the repo should have right now: `warm` inside the
    /// post-job window, the 24/7 `reserved` floor outside it.
    fn floor(&self, rc: &RepoConfig) -> u32 {
        if self.warm_until(rc).is_some() {
            rc.warm.max(rc.reserved)
        } else {
            rc.reserved
        }
    }

    pub fn log(&self, level: &str, source: &str, msg: &str) {
        let line = format!("[{level}] [{source}] {msg}");
        if let Some(log) = &self.service_log {
            if let Err(error) = log.lock().unwrap().write_line(&line) {
                eprintln!("could not write service log: {error}");
            }
        } else {
            println!("{line}");
        }
        self.store.lock().unwrap().event(level, source, msg);
        let _ = self.change_tx.send(json!({
            "ts": now(), "kind": "log", "level": level, "source": source, "msg": msg,
        }));
    }

    /// Emit a typed event for agent consumers. Live-stream only — the
    /// adjacent log() call already journals the human-readable line.
    pub fn emit(&self, kind: &str, mut data: Value) {
        data["ts"] = json!(now());
        data["kind"] = json!(kind);
        let _ = self.change_tx.send(data);
    }

    /// Busy runners whose CPU weight no longer fits the leases and the other
    /// running jobs, with the weight to set. Marks them as set.
    pub fn stale_runner_weights(
        &self,
        leases: &[crate::lease::Lease],
    ) -> Vec<(crate::config::RuntimeKind, String, u32)> {
        let mut runners = self.runners.lock().unwrap();
        let busy: Vec<(String, String)> = runners
            .iter()
            .filter(|(_, r)| r.state == RunnerState::Busy)
            .map(|(name, r)| (name.clone(), r.repo_cfg.repo.clone()))
            .collect();
        crate::lease::runner_weights(&busy, leases)
            .into_iter()
            .filter_map(|(name, weight)| {
                let info = runners.get_mut(&name)?;
                (info.cpu_weight != Some(weight)).then(|| {
                    info.cpu_weight = Some(weight);
                    (info.repo_cfg.runtime, info.container_id.clone(), weight)
                })
            })
            .collect()
    }

    fn live_count(&self, repo: Option<&str>) -> u32 {
        self.runners
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.state.occupies_slot() && repo.is_none_or(|repo| r.repo_cfg.repo == repo))
            .count() as u32
    }

    fn reserve_runner(&self, name: String, mut info: RunnerInfo) -> bool {
        let mut runners = self.runners.lock().unwrap();
        let repo_slots = runners
            .values()
            .filter(|r| r.state.occupies_slot() && r.repo_cfg.repo == info.repo_cfg.repo)
            .count() as u32;
        let total_slots = runners.values().filter(|r| r.state.occupies_slot()).count() as u32;
        if repo_slots >= info.repo_cfg.max || total_slots >= self.config.max_total_runners {
            return false;
        }
        if info.repo_cfg.docker_layer_cache {
            let used: HashSet<u32> = runners
                .values()
                .filter(|runner| {
                    runner.holds_cache_slot() && runner.repo_cfg.repo == info.repo_cfg.repo
                })
                .filter_map(|runner| runner.docker_cache_slot)
                .collect();
            let Some(slot) = (0..info.repo_cfg.max).find(|slot| !used.contains(slot)) else {
                return false;
            };
            info.docker_cache_slot = Some(slot);
        }
        runners.insert(name, info);
        true
    }

    /// Stop counting a runner against the repo and global caps. With `exited`
    /// (its container is gone) its cache lane is free for the next runner too.
    fn release_slot(&self, name: &str, exited: bool) -> Option<RunnerInfo> {
        let mut runners = self.runners.lock().unwrap();
        let info = runners.get_mut(name)?;
        if info.state != RunnerState::Draining {
            info.state = RunnerState::Draining;
            info.draining_since = Some(now());
        }
        info.exited |= exited;
        Some(info.clone())
    }

    fn update_caffeinate(&self) {
        let wanted = self
            .runners
            .lock()
            .unwrap()
            .values()
            .any(|r| r.state == RunnerState::Busy && r.repo_cfg.caffeinate);
        let mut guard = self.caffeinate.lock().unwrap();
        if wanted && guard.is_none() {
            *guard = tokio::process::Command::new("caffeinate")
                .arg("-is")
                .kill_on_drop(true)
                .spawn()
                .ok(); // absent on non-macOS: fine, jobs just don't hold wake
        } else if !wanted {
            if let Some(mut child) = guard.take() {
                let _ = child.start_kill();
            }
        }
    }

    pub fn snapshot(&self) -> Value {
        let leases: Vec<_> = self.store.lock().unwrap().leases();
        let runners = self.runners.lock().unwrap();
        let repo_capacity: u32 = self.config.repos.iter().map(|rc| rc.max).sum();
        json!({
            "degraded": *self.degraded.lock().unwrap(),
            "capacity": repo_capacity.min(self.config.max_total_runners),
            "max_total_runners": self.config.max_total_runners,
            "leases": leases.iter().filter(|l| l.expires_at > now()).collect::<Vec<_>>(),
            "repos": self.config.repos.iter().map(|rc| json!({
                "repo": rc.repo,
                "runtime": rc.runtime.name(),
                "reserved": rc.reserved,
                "warm": rc.warm,
                "warm_for_min": rc.warm_for_min,
                "max": rc.max,
                "docker_layer_cache": rc.docker_layer_cache,
                "floor": self.floor(rc),
                "warm_until": self.warm_until(rc),
                "live": runners.values()
                    .filter(|r| r.state.live() && r.repo_cfg.repo == rc.repo).count(),
                "draining": runners.values()
                    .filter(|r| r.state == RunnerState::Draining && r.repo_cfg.repo == rc.repo).count(),
            })).collect::<Vec<_>>(),
            // Teardowns in progress. They hold no slot; listed so it shows.
            "draining": runners.iter()
                .filter(|(_, r)| r.state == RunnerState::Draining)
                .map(|(name, r)| json!({
                    "name": name,
                    "repo": r.repo_cfg.repo,
                    "job": r.job,
                    "draining_since": r.draining_since,
                    "exited": r.exited,
                })).collect::<Vec<_>>(),
            "runners": runners.iter()
                .filter(|(_, r)| r.state.live())
                .map(|(name, r)| json!({
                    "name": name,
                    "repo": r.repo_cfg.repo,
                    "runtime": r.repo_cfg.runtime.name(),
                    "container_id": r.container_id,
                    "state": r.state.name(),
                    "created_at": r.created_at,
                    "busy_at": r.busy_at,
                    "job": r.job,
                    "log_tail": r.log_tail.iter().rev().take(8).rev().map(|(_, line)| line).collect::<Vec<_>>(),
                    "cpu_pct": r.cpu_pct,
                    "mem_bytes": r.mem_bytes,
                    "docker_cache_slot": r.docker_cache_slot,
                })).collect::<Vec<_>>(),
        })
    }
}

// -- lifecycle ---------------------------------------------------------------

pub async fn start(app: Arc<App>) {
    // A restart shouldn't forget an open warm window (or open one that had
    // already closed).
    let seeded = app.store.lock().unwrap().last_job_at();
    *app.last_job_at.lock().unwrap() = seeded;
    check_runtimes(&app).await;
    run_cleanup(&app).await;
    adopt_orphans(&app).await;
    sweep_registrations(&app).await;
    for repo_cfg in app.config.repos.clone() {
        top_up(&app, &repo_cfg).await;
    }
    tokio::spawn(watchdog(app.clone()));
    tokio::spawn(stats_sampler(app.clone()));
    tokio::spawn(burst_poller(app.clone()));
    tokio::spawn(crate::lease::applier(app.clone()));
    app.log("info", "scheduler", "started");
}

async fn run_cleanup(app: &Arc<App>) {
    let _guard = app.cleanup_lock.lock().await;
    let report = crate::cleanup::run(&app.config, &app.store, false).await;
    if report.removed > 0
        || report.repaired > 0
        || report.stale_references > 0
        || report.pruned_jobs > 0
        || report.pruned_events > 0
    {
        app.log("info", "cleanup", &report.summary());
    }
    for error in report.errors {
        app.log("warn", "cleanup", &error);
    }
}

/// Queued-jobs poll, only for repos that can burst (max > reserved —
/// which includes fully on-demand repos with reserved = 0). Spawns until
/// every queued job has a listener, within per-repo and global caps,
/// stopping other repos' idle listeners when the global cap is what's in
/// the way.
async fn burst_poller(app: Arc<App>) {
    let bursty: Vec<RepoConfig> = app
        .config
        .repos
        .iter()
        .filter(|rc| rc.max > rc.reserved)
        .cloned()
        .collect();
    if bursty.is_empty() {
        return; // pure event-driven config: no polling at all
    }
    loop {
        tokio::time::sleep(Duration::from_secs(app.config.poll_interval_s)).await;
        burst_once(&app, &bursty).await;
    }
}

/// When to look for queued jobs after one starts or ends, in seconds, rather than
/// leave them to the next poll. A push queues several jobs at once, and a waiting
/// listener takes only one; a job's end queues the jobs that `needs:` it, within a
/// few seconds.
const POLLS_AFTER_START_S: &[u64] = &[2];
const POLLS_AFTER_END_S: &[u64] = &[2, 6];

async fn follow_up_polls(app: &Arc<App>, repo_cfg: &RepoConfig, after_s: &[u64]) {
    if repo_cfg.max <= repo_cfg.reserved {
        return;
    }
    let mut waited = 0;
    for &at in after_s {
        tokio::time::sleep(Duration::from_secs(at - waited)).await;
        waited = at;
        burst_once(app, std::slice::from_ref(repo_cfg)).await;
    }
}

/// A listener younger than this is never preempted: it may be picking up the
/// job it was started for.
const PREEMPT_GRACE_S: f64 = 60.0;

async fn burst_once(app: &Arc<App>, bursty: &[RepoConfig]) {
    let _guard = app.burst_lock.lock().await;
    if app.github.limited_for().is_some() {
        return;
    }
    // Poll every repo before acting: preemption may only take listeners from
    // repos known to have nothing queued.
    let counts = bursty.iter().map(|repo_cfg| async move {
        if app
            .degraded
            .lock()
            .unwrap()
            .contains_key(repo_cfg.runtime.name())
        {
            return None;
        }
        let count = app
            .github
            .count_queued_jobs(&repo_cfg.repo, &repo_cfg.labels)
            .await
            .ok()?;
        Some((repo_cfg.repo.clone(), count))
    });
    let queued: HashMap<String, u32> = futures::future::join_all(counts)
        .await
        .into_iter()
        .flatten()
        .collect();
    if let Some(left) = app.github.limited_for() {
        let left = left.as_secs();
        app.log(
            "warn",
            "github",
            &format!("over GitHub's request limit; not looking for queued jobs for {left}s"),
        );
    }
    for repo_cfg in bursty {
        let waiting = queued.get(&repo_cfg.repo).copied().unwrap_or(0);
        let mut want = burst_need(&app.runners.lock().unwrap(), repo_cfg, waiting);
        if want == 0 {
            app.held_bursts.lock().unwrap().remove(&repo_cfg.repo);
            continue;
        }
        // While runners keep failing (spawn errors, exits without a job),
        // probe with one at a time.
        if app
            .backoff
            .lock()
            .unwrap()
            .get(&repo_cfg.repo)
            .is_some_and(|failures| *failures >= 2)
        {
            want = 1;
        }
        if !memory_allows_spawn(app) || !dockerd_allows_spawn(app) {
            return;
        }
        let free = app
            .config
            .max_total_runners
            .saturating_sub(app.live_count(None));
        if free < want {
            preempt(app, repo_cfg, want - free, &queued).await;
        }
        // Reserve now, launch in the background: one slow `docker run` must
        // not hold up the others or the next poll.
        let mut started = 0;
        for _ in 0..want {
            // Each one started counts against the memory left for the next.
            if started > 0 && !memory_allows_spawn(app) {
                break;
            }
            let Some(name) = reserve_new_runner(app, repo_cfg) else {
                break;
            };
            started += 1;
            let app = app.clone();
            let repo_cfg = repo_cfg.clone();
            tokio::spawn(async move {
                launch_runner(&app, &repo_cfg, name).await;
            });
        }
        // Fewer than wanted: the global cap after preemption, every cache lane
        // still mounted by a container that hasn't exited yet, or no memory left.
        let held = if started < want {
            format!(
                " ({} held back: no free slot, cache lane or memory)",
                want - started
            )
        } else {
            String::new()
        };
        if !news_in_burst(app, &repo_cfg.repo, waiting, want, started) {
            continue;
        }
        app.log(
            "info",
            "burst",
            &format!(
                "{}: {waiting} queued job(s), starting {started} runner(s){held}",
                repo_cfg.repo
            ),
        );
        app.emit(
            "burst",
            json!({"repo": repo_cfg.repo, "queued": waiting, "starting": started, "wanted": want}),
        );
    }
}

/// Whether a burst is worth logging: always when it started something, and once
/// for each new pair of numbers while nothing can start, not at every poll.
fn news_in_burst(app: &App, repo: &str, waiting: u32, want: u32, started: u32) -> bool {
    let mut held = app.held_bursts.lock().unwrap();
    if started > 0 {
        held.remove(repo);
        return true;
    }
    held.insert(repo.to_string(), (waiting, want)) != Some((waiting, want))
}

/// How many runners to start for `queued` jobs: one per job without a
/// listener (or a runner on its way to listening), within the repo's max.
fn burst_need(runners: &HashMap<String, RunnerInfo>, rc: &RepoConfig, queued: u32) -> u32 {
    let mine = || runners.values().filter(|r| r.repo_cfg.repo == rc.repo);
    let ready = mine()
        .filter(|r| {
            !r.decaying && matches!(r.state, RunnerState::Starting | RunnerState::Listening)
        })
        .count() as u32;
    let occupying = mine().filter(|r| r.state.occupies_slot()).count() as u32;
    queued
        .saturating_sub(ready)
        .min(rc.max.saturating_sub(occupying))
}

/// Idle listeners to stop so `repo` can start `needed` more runners: only
/// other repos' listeners, only from repos the poll found with nothing
/// queued (no job of theirs is about to land on one), never below a repo's
/// 24/7 `reserved` floor, never one younger than `grace_s`. Oldest first.
fn preemption_victims(
    runners: &HashMap<String, RunnerInfo>,
    repo: &str,
    needed: u32,
    queued: &HashMap<String, u32>,
    grace_s: f64,
    ts: f64,
) -> Vec<String> {
    // Per repo, live runners above its reserved floor: the most it can give up.
    let mut live: HashMap<&str, (u32, u32)> = HashMap::new();
    for r in runners.values().filter(|r| r.state.live()) {
        live.entry(r.repo_cfg.repo.as_str())
            .or_insert((0, r.repo_cfg.reserved))
            .0 += 1;
    }
    let mut spare: HashMap<&str, u32> = live
        .into_iter()
        .map(|(repo, (count, reserved))| (repo, count.saturating_sub(reserved)))
        .collect();
    let mut idle: Vec<(&String, &RunnerInfo)> = runners
        .iter()
        .filter(|(_, r)| {
            r.state == RunnerState::Listening
                && !r.decaying
                && r.repo_cfg.repo != repo
                && queued.get(&r.repo_cfg.repo) == Some(&0)
                && ts - r.created_at >= grace_s
        })
        .collect();
    idle.sort_by(|a, b| a.1.created_at.total_cmp(&b.1.created_at));
    let mut out = Vec::new();
    for (name, r) in idle {
        if out.len() as u32 >= needed {
            break;
        }
        let Some(count) = spare.get_mut(r.repo_cfg.repo.as_str()) else {
            continue;
        };
        if *count > 0 {
            *count -= 1;
            out.push(name.clone());
        }
    }
    out
}

/// Stop up to `needed` idle listeners of other repos so `repo_cfg`'s queued
/// jobs get their slots. They drain at once (the slot is free before the
/// kill lands); the reap path treats them like decay, with no backoff.
async fn preempt(
    app: &Arc<App>,
    repo_cfg: &RepoConfig,
    needed: u32,
    queued: &HashMap<String, u32>,
) {
    let victims: Vec<(String, String, crate::config::RuntimeKind, String)> = {
        let mut runners = app.runners.lock().unwrap();
        let names = preemption_victims(
            &runners,
            &repo_cfg.repo,
            needed,
            queued,
            PREEMPT_GRACE_S,
            now(),
        );
        names
            .into_iter()
            .filter_map(|name| {
                let info = runners.get_mut(&name)?;
                info.decaying = true;
                info.state = RunnerState::Draining;
                info.draining_since = Some(now());
                Some((
                    name,
                    info.repo_cfg.repo.clone(),
                    info.repo_cfg.runtime,
                    info.container_id.clone(),
                ))
            })
            .collect()
    };
    for (name, victim_repo, kind, container_id) in victims {
        app.log(
            "info",
            "preempt",
            &format!(
                "{name} idle for {victim_repo}; stopping it for {}'s queued jobs",
                repo_cfg.repo
            ),
        );
        app.emit(
            "preempt",
            json!({"runner": name, "repo": victim_repo, "for": repo_cfg.repo}),
        );
        // Not awaited: its slot is already free, and under I/O load a
        // `docker kill` has taken minutes, which stalled every repo's poll.
        tokio::spawn(async move { kind.kill(&container_id).await });
    }
}

/// Sample per-runner CPU/memory: every 15s while a job is running (the
/// per-job peak feeds the journal), once a minute while runners only listen,
/// and not at all when there are none. Keeps the live values for the
/// dashboard and the per-runner peak for the job journal.
async fn stats_sampler(app: Arc<App>) {
    let mut tick = 0u32;
    loop {
        tokio::time::sleep(Duration::from_secs(15)).await;
        tick += 1;
        let (by_kind, any_busy) = {
            let runners = app.runners.lock().unwrap();
            let mut m: std::collections::HashMap<_, Vec<String>> = std::collections::HashMap::new();
            let mut busy = false;
            for (name, info) in runners.iter() {
                if info.state.live() {
                    m.entry(info.repo_cfg.runtime)
                        .or_default()
                        .push(name.clone());
                    busy |= info.state == RunnerState::Busy;
                }
            }
            (m, busy)
        };
        if by_kind.is_empty() || (!any_busy && !tick.is_multiple_of(4)) {
            continue;
        }
        let mut changed = false;
        for (kind, names) in by_kind {
            let samples = kind.stats(&names).await;
            let mut runners = app.runners.lock().unwrap();
            for (name, (cpu, mem)) in samples {
                if let Some(info) = runners.get_mut(&name) {
                    info.cpu_pct = cpu;
                    info.mem_bytes = mem;
                    if info.state == RunnerState::Busy {
                        info.peak_mem_bytes = info.peak_mem_bytes.max(mem);
                        info.cpu_sample_sum += cpu;
                        info.cpu_sample_count += 1;
                        info.peak_cpu_pct = info.peak_cpu_pct.max(cpu);
                    }
                    changed = true;
                }
            }
        }
        if changed {
            app.emit("stats", json!({}));
        }
    }
}

async fn check_runtimes(app: &Arc<App>) {
    let kinds: Vec<_> = {
        let mut kinds: Vec<_> = app.config.repos.iter().map(|rc| rc.runtime).collect();
        kinds.dedup();
        kinds
    };
    for kind in kinds {
        match kind.available().await {
            Some(reason) => {
                app.log(
                    "warn",
                    "runtime",
                    &format!("{} degraded: {reason}", kind.name()),
                );
                app.degraded
                    .lock()
                    .unwrap()
                    .insert(kind.name().into(), reason);
            }
            None => {
                app.degraded.lock().unwrap().remove(kind.name());
            }
        }
    }
}

/// Crash recovery: re-adopt live managed containers, reap exited ones.
async fn adopt_orphans(app: &Arc<App>) {
    let degraded: Vec<String> = app.degraded.lock().unwrap().keys().cloned().collect();
    let mut kinds: Vec<_> = app.config.repos.iter().map(|rc| rc.runtime).collect();
    kinds.dedup();
    for kind in kinds {
        if degraded.contains(&kind.name().to_string()) {
            continue;
        }
        let Ok(containers) = kind.list_managed().await else {
            continue;
        };
        for mc in containers {
            let repo_cfg = app
                .config
                .repos
                .iter()
                .find(|rc| rc.repo == mc.repo && rc.runtime == kind)
                .cloned();
            match (mc.running, repo_cfg) {
                (true, Some(repo_cfg)) => {
                    let mut info =
                        RunnerInfo::new(repo_cfg, RunnerState::Listening, mc.container_id.clone());
                    info.docker_cache_slot = mc.docker_cache_slot;
                    if let Some(slot) = info.docker_cache_slot {
                        app.store.lock().unwrap().touch_docker_cache(
                            &cache_volume_name(&info.repo_cfg.repo, slot),
                            &info.repo_cfg.repo,
                            slot,
                        );
                    }
                    app.runners
                        .lock()
                        .unwrap()
                        .insert(mc.runner_name.clone(), info);
                    start_watchers(app, &mc.runner_name, kind, &mc.container_id);
                    app.log(
                        "info",
                        "recover",
                        &format!("re-adopted running runner {}", mc.runner_name),
                    );
                }
                _ => {
                    // In the background: under I/O load a `docker rm` has taken
                    // minutes, and startup (all scheduling) used to wait for it.
                    let app = app.clone();
                    tokio::spawn(async move {
                        if remove_container(&app, kind, &mc.container_id, &mc.runner_name).await {
                            app.log(
                                "info",
                                "recover",
                                &format!("reaped stale container {}", mc.runner_name),
                            );
                        }
                    });
                }
            }
        }
    }
}

/// Delete offline hr-* registrations that have no live container.
async fn sweep_registrations(app: &Arc<App>) {
    for repo_cfg in &app.config.repos {
        let Ok(registrations) = app.github.list_runners(&repo_cfg.repo).await else {
            app.log(
                "warn",
                "recover",
                &format!("registration sweep failed for {}", repo_cfg.repo),
            );
            continue;
        };
        let prefix = format!("hr-{}-", repo_cfg.slug());
        for reg in registrations {
            let name = reg["name"].as_str().unwrap_or_default().to_string();
            let live = app.runners.lock().unwrap().contains_key(&name);
            if name.starts_with(&prefix) && reg["status"].as_str() == Some("offline") && !live {
                if let Some(id) = reg["id"].as_i64() {
                    if app.github.delete_runner(&repo_cfg.repo, id).await.is_ok() {
                        app.log(
                            "info",
                            "recover",
                            &format!("deleted orphan registration {name}"),
                        );
                    }
                }
            }
        }
    }
}

// -- pool management ---------------------------------------------------------

async fn top_up(app: &Arc<App>, repo_cfg: &RepoConfig) {
    if app
        .degraded
        .lock()
        .unwrap()
        .contains_key(repo_cfg.runtime.name())
    {
        return;
    }
    while app.live_count(Some(&repo_cfg.repo)) < app.floor(repo_cfg)
        && app.live_count(None) < app.config.max_total_runners
    {
        if !spawn_runner(app, repo_cfg).await {
            break;
        }
    }
}

/// Whether the host has room for another runner, once the ones just started have
/// grown to what their repo's jobs use: a burst starts several within seconds, all
/// before any of them shows up in MemAvailable. Logs only when the answer changes,
/// so a long hold doesn't flood the journal.
fn memory_allows_spawn(app: &Arc<App>) -> bool {
    static HOLDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let min_gb = app.config.min_available_memory_gb;
    if min_gb == 0 {
        return true;
    }
    let Some(host_gb) = host_memory_available_gb() else {
        return true;
    };
    let available_gb = host_gb - memory_still_to_come_gb(app);
    let allows = available_gb >= min_gb as f64;
    if HOLDING.swap(!allows, std::sync::atomic::Ordering::Relaxed) == allows {
        let msg = if allows {
            format!("{available_gb:.1} GiB available again; starting runners")
        } else {
            format!(
                "only {available_gb:.1} GiB available after what running jobs still need \
                 (min {min_gb}); holding new runners"
            )
        };
        app.log("info", "memory", &msg);
        app.emit(
            "memory_hold",
            json!({"holding": !allows, "available_gb": available_gb, "min_gb": min_gb}),
        );
    }
    allows
}

/// GiB that runners with a job, or about to get one, have yet to use: for each, its
/// repo's average peak less what it uses now.
fn memory_still_to_come_gb(app: &Arc<App>) -> f64 {
    let ts = now();
    let using: Vec<(String, f64)> = app
        .runners
        .lock()
        .unwrap()
        .values()
        .filter(|r| match r.state {
            RunnerState::Starting | RunnerState::Busy => true,
            RunnerState::Listening => ts - r.created_at < PREEMPT_GRACE_S,
            _ => false,
        })
        .map(|r| (r.repo_cfg.repo.clone(), r.mem_bytes as f64))
        .collect();
    let store = app.store.lock().unwrap();
    using
        .iter()
        .map(|(repo, bytes)| {
            let peak_gb = store.average_peak_mem_mb(repo) / 1024.0;
            (peak_gb - bytes / (1024.0 * 1024.0 * 1024.0)).max(0.0)
        })
        .sum()
}

/// MemAvailable from /proc/meminfo, in GiB (None off Linux).
fn host_memory_available_gb() -> Option<f64> {
    parse_mem_available_gb(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

/// Above this share of the last 10 s with every task stalled on I/O (PSI "full
/// avg10"), a failed job's workspace is not kept: committing a workspace of several
/// GB then holds the draining runner, and the disk, for ten minutes or more.
const SNAPSHOT_MAX_IO_FULL_PCT: f64 = 10.0;

/// The host's PSI "full avg10" for I/O (None off Linux).
fn io_full_avg10_pct() -> Option<f64> {
    parse_io_full_avg10(&std::fs::read_to_string("/proc/pressure/io").ok()?)
}

pub(crate) fn parse_io_full_avg10(psi: &str) -> Option<f64> {
    let line = psi.lines().find(|l| l.starts_with("full "))?;
    let field = line
        .split_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))?;
    field.parse().ok()
}

pub(crate) fn parse_mem_available_gb(meminfo: &str) -> Option<f64> {
    let line = meminfo.lines().find(|l| l.starts_with("MemAvailable:"))?;
    let kb: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / (1024.0 * 1024.0))
}

/// Remove a runner's container, logging a removal that was slow or failed. Returns
/// whether it is gone.
async fn remove_container(
    app: &Arc<App>,
    kind: crate::config::RuntimeKind,
    container_id: &str,
    name: &str,
) -> bool {
    let started = std::time::Instant::now();
    let result = kind.remove(container_id).await;
    let secs = started.elapsed().as_secs();
    match result {
        Ok(()) => {
            if secs >= SLOW_REMOVE_S {
                app.log(
                    "warn",
                    "dockerd",
                    &format!("removing {name} took {secs}s, waiting for other removals included"),
                );
            }
            true
        }
        Err(error) => {
            app.log(
                "warn",
                "dockerd",
                &format!("could not remove {name} in {secs}s ({error}); the next homerunner start removes it"),
            );
            false
        }
    }
}

const SLOW_REMOVE_S: u64 = 60;

/// Set while `dockerd_allows_spawn` is holding new runners.
static DOCKERD_HOLDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether dockerd is keeping up. While a container create or removal has been
/// stuck for `dockerd_stall_s` (the disk stalled under it), new runners wait: their
/// creates would only queue behind it, and their jobs' writes would add to what
/// stalled it. Logs only when the answer changes.
fn dockerd_allows_spawn(app: &Arc<App>) -> bool {
    let limit_s = app.config.dockerd_stall_s;
    if limit_s == 0 {
        return true;
    }
    let stuck = crate::runtime::oldest_in_flight().filter(|(_, age)| age.as_secs() >= limit_s);
    let allows = stuck.is_none();
    if DOCKERD_HOLDING.swap(!allows, std::sync::atomic::Ordering::Relaxed) == allows {
        let msg = match &stuck {
            None => "dockerd is keeping up again; starting runners".to_string(),
            Some((what, age)) => format!(
                "dockerd stalled: `{what}` has been running {}s (the disk is likely saturated); holding new runners",
                age.as_secs()
            ),
        };
        app.log(if allows { "info" } else { "warn" }, "dockerd", &msg);
        app.emit(
            "dockerd_hold",
            json!({
                "holding": !allows,
                "operation": stuck.as_ref().map(|(what, _)| what.clone()),
                "age_s": stuck.as_ref().map(|(_, age)| age.as_secs()),
            }),
        );
    }
    allows
}

async fn spawn_runner(app: &Arc<App>, repo_cfg: &RepoConfig) -> bool {
    if !memory_allows_spawn(app) || !dockerd_allows_spawn(app) {
        return false;
    }
    let Some(name) = reserve_new_runner(app, repo_cfg) else {
        return false;
    };
    launch_runner(app, repo_cfg, name).await
}

/// Reserve a slot (and cache lane) for a new runner, before awaiting GitHub
/// or the runtime. Reap/top-up/burst tasks run concurrently and otherwise
/// can race past the per-repo or global cap.
fn reserve_new_runner(app: &Arc<App>, repo_cfg: &RepoConfig) -> Option<String> {
    let name = format!(
        "hr-{}-{:06x}",
        repo_cfg.slug(),
        rand::random::<u32>() & 0xff_ffff
    );
    let info = RunnerInfo::new(repo_cfg.clone(), RunnerState::Starting, String::new());
    app.reserve_runner(name.clone(), info).then_some(name)
}

/// Register and start a runner whose slot `reserve_new_runner` holds.
async fn launch_runner(app: &Arc<App>, repo_cfg: &RepoConfig, name: String) -> bool {
    let docker_cache_slot = app
        .runners
        .lock()
        .unwrap()
        .get(&name)
        .and_then(|runner| runner.docker_cache_slot);
    let docker_cache_volume = docker_cache_slot.map(|slot| cache_volume_name(&repo_cfg.repo, slot));

    let spawned = async {
        if let (Some(slot), Some(volume)) = (docker_cache_slot, docker_cache_volume.as_deref()) {
            repo_cfg
                .runtime
                .ensure_docker_cache_volume(volume, &repo_cfg.repo, slot)
                .await?;
            app.store
                .lock()
                .unwrap()
                .touch_docker_cache(volume, &repo_cfg.repo, slot);
        }
        let (gh_id, jit) = app
            .github
            .generate_jitconfig(&repo_cfg.repo, &name, &repo_cfg.labels)
            .await?;
        let container_id = repo_cfg
            .runtime
            .spawn(&crate::runtime::SpawnSpec {
                runner_name: &name,
                repo: &repo_cfg.repo,
                image: &repo_cfg.image,
                jit_config: &jit,
                registry_mirror: repo_cfg.registry_mirror.as_deref(),
                docker_cache_volume: docker_cache_volume.as_deref(),
                docker_cache_slot,
                build_cache_max_gb: app.config.build_cache_max_gb,
                cpus: repo_cfg.cpus,
                memory_gb: repo_cfg.memory_gb,
                gpu: repo_cfg.gpu,
                docker_tmpfs_gb: repo_cfg.docker_tmpfs_gb,
            })
            .await?;
        anyhow::Ok((gh_id, container_id))
    }
    .await;

    match spawned {
        Ok((gh_id, container_id)) => {
            {
                let mut runners = app.runners.lock().unwrap();
                let Some(current) = runners.get_mut(&name) else {
                    return false;
                };
                current.state = RunnerState::Listening;
                current.gh_runner_id = Some(gh_id);
                current.container_id = container_id.clone();
            }
            start_watchers(app, &name, repo_cfg.runtime, &container_id);
            app.log(
                "info",
                "spawn",
                &format!("{name} listening for {}", repo_cfg.repo),
            );
            app.emit(
                "runner_listening",
                json!({"runner": name, "repo": repo_cfg.repo}),
            );
            true
        }
        Err(err) => {
            *app.backoff
                .lock()
                .unwrap()
                .entry(repo_cfg.repo.clone())
                .or_default() += 1;
            app.runners.lock().unwrap().remove(&name);
            app.log("error", "spawn", &format!("{name} failed: {err}"));
            false
        }
    }
}

fn start_watchers(
    app: &Arc<App>,
    name: &str,
    kind: crate::config::RuntimeKind,
    container_id: &str,
) {
    tokio::spawn(watch_exit(
        app.clone(),
        name.to_string(),
        kind,
        container_id.to_string(),
    ));
    tokio::spawn(watch_logs(
        app.clone(),
        name.to_string(),
        kind,
        container_id.to_string(),
    ));
}

// -- per-runner watchers (local events only) ---------------------------------

async fn watch_exit(
    app: Arc<App>,
    name: String,
    kind: crate::config::RuntimeKind,
    container_id: String,
) {
    let code = kind.wait(&container_id).await;

    // The container is gone, so its slot and cache lane are free now: queued
    // jobs never wait on the post-mortem capture, removal and cleanup below.
    let Some(released) = app.release_slot(&name, true) else {
        remove_container(&app, kind, &container_id, &name).await;
        return;
    };
    let exited_at = now();
    let repo_cfg = released.repo_cfg.clone();
    let delay = {
        let mut backoff = app.backoff.lock().unwrap();
        let entry = backoff.entry(repo_cfg.repo.clone()).or_default();
        if released.ran_job {
            *entry = 0;
            0
        } else if released.decaying {
            0 // deliberate scale-down or preemption, not a crash
        } else {
            *entry += 1;
            60u64.min(2u64.pow((*entry).min(6)))
        }
    };
    if released.ran_job {
        app.touch_job(&repo_cfg.repo);
    }
    app.update_caffeinate();
    {
        let app = app.clone();
        let repo_cfg = repo_cfg.clone();
        tokio::spawn(async move {
            if delay > 0 {
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
            top_up(&app, &repo_cfg).await;
        });
    }

    // The conclusion arrives via the log watcher; give it a moment to land
    // before deciding whether this workspace is worth keeping.
    for _ in 0..6 {
        let settled = app
            .runners
            .lock()
            .unwrap()
            .get(&name)
            .map(|i| !i.ran_job || !i.job["conclusion"].is_null())
            .unwrap_or(true);
        if settled {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let info = app
        .runners
        .lock()
        .unwrap()
        .get(&name)
        .cloned()
        .unwrap_or(released);
    let ran_job = info.ran_job;
    let job_id = info.job["job_id"].as_i64();

    // Post-mortem capture, before the container is destroyed: the runner's
    // _diag logs (verbose per-step output) always; the whole workspace when
    // the job failed or a matching monitor requested retention.
    let mut log_dir: Option<String> = None;
    let mut kept_image: Option<String> = None;
    let oom = ran_job && kind.oom_killed(&container_id).await;
    if ran_job {
        let key = job_id
            .map(|i| i.to_string())
            .unwrap_or_else(|| name.clone());
        let dir = app.config.data_dir.join("jobs").join(&key);
        let _ = std::fs::create_dir_all(&dir);
        let diag_dest = dir.join("diag");
        if kind
            .copy_out(
                &container_id,
                "/home/runner/_diag",
                &diag_dest.to_string_lossy(),
            )
            .await
            .is_ok()
        {
            log_dir = Some(dir.to_string_lossy().into_owned());
        }
        let worker_log = crate::agent::read_worker_logs(&json!({"log_dir": log_dir})).ok();
        let failures = if info.job["conclusion"].as_str() == Some("failure") {
            app.store.lock().unwrap().consecutive_failures(
                &repo_cfg.repo,
                info.job["workflow"].as_str(),
                info.job["job_name"].as_str(),
                info.job["head_branch"].as_str(),
                job_id,
            )
        } else {
            0
        };
        let mut retain_for_monitor = info.retain_workspace;
        let mut monitor_alerts = Vec::new();
        for monitor in &app.config.monitors {
            if info.monitor_alerts.contains(&monitor.name)
                || !crate::monitor::matches_scope(monitor, &repo_cfg.repo, &info.job)
            {
                continue;
            }
            let reasons = crate::monitor::completion_reasons(
                monitor,
                info.job["conclusion"].as_str(),
                oom,
                worker_log.as_deref(),
                failures,
            );
            if !reasons.is_empty() {
                retain_for_monitor |= monitor.retain_workspace;
                monitor_alerts.push((monitor.name.clone(), reasons));
            }
        }
        for (monitor, reasons) in &monitor_alerts {
            app.log(
                "warn",
                "monitor",
                &format!("{monitor} matched {name}: {}", reasons.join(", ")),
            );
            app.emit(
                "monitor_alert",
                json!({
                    "monitor": monitor,
                    "runner": name,
                    "repo": repo_cfg.repo,
                    "job_id": job_id,
                    "reasons": reasons,
                    "retain_workspace": retain_for_monitor,
                }),
            );
        }
        let meta = json!({
            "job": info.job,
            "runner": name,
            "repo": repo_cfg.repo,
            "exit_code": code,
            "oom": oom,
            "monitor_alerts": monitor_alerts,
        });
        let _ = std::fs::write(dir.join("meta.json"), meta.to_string());

        let failed = info.job["conclusion"].as_str() == Some("failure");
        let wants_snapshot =
            (failed || retain_for_monitor) && app.config.keep_failed_workspaces > 0;
        let io_stall = wants_snapshot
            .then(io_full_avg10_pct)
            .flatten()
            .filter(|pct| *pct >= SNAPSHOT_MAX_IO_FULL_PCT);
        if let Some(pct) = io_stall {
            app.log(
                "info",
                "keep",
                &format!(
                    "not keeping {name}'s workspace: the disk is busy ({pct:.0}% of the last 10s fully stalled on I/O)"
                ),
            );
        }
        if wants_snapshot && io_stall.is_none() {
            let tag = format!("homerunner-kept:{key}");
            match kind.commit_image(&container_id, &tag).await {
                Ok(()) => {
                    kept_image = Some(tag.clone());
                    app.log(
                        "info",
                        "keep",
                        &format!("kept workspace as {tag} (homerunner exec {key})"),
                    );
                    app.emit(
                        "workspace_kept",
                        json!({"runner": name, "image": tag, "job": key}),
                    );
                }
                Err(e) => app.log(
                    "warn",
                    "keep",
                    &format!("could not keep workspace for {name}: {e}"),
                ),
            }
        }
    }
    if let Some(slot) = info.docker_cache_slot {
        app.store.lock().unwrap().touch_docker_cache(
            &cache_volume_name(&repo_cfg.repo, slot),
            &repo_cfg.repo,
            slot,
        );
    }
    remove_container(&app, kind, &container_id, &name).await;
    let peak_mb = (info.peak_mem_bytes as f64 / (1024.0 * 1024.0)).round();
    let cpu_avg_pct =
        (info.cpu_sample_count > 0).then(|| info.cpu_sample_sum / info.cpu_sample_count as f64);
    let cpu_peak_pct = (info.cpu_sample_count > 0).then_some(info.peak_cpu_pct);
    if let Some(id) = job_id {
        let store = app.store.lock().unwrap();
        store.set_job_artifacts(
            id,
            log_dir.as_deref(),
            kept_image.as_deref(),
            kept_image.as_ref().map(|_| kind.name()),
        );
        // The log-line handler can only persist the conclusion if enrichment
        // had already resolved the job id by then; settle it here regardless.
        if let Some(conclusion) = info.job["conclusion"].as_str() {
            let completed_at = info.job["completed_at"].as_f64().unwrap_or(exited_at);
            store.job_concluded(id, conclusion, completed_at);
        }
        if peak_mb > 0.0 || oom || cpu_avg_pct.is_some() {
            store.set_job_resources(id, peak_mb, oom, cpu_avg_pct, cpu_peak_pct);
        }
    } else if ran_job {
        // Enrichment hasn't found the job id yet (short jobs often outrun the
        // API); park the outcome for enrich_job to apply when it lands.
        app.pending_outcomes.lock().unwrap().insert(
            name.clone(),
            json!({
                "conclusion": info.job["conclusion"],
                "completed_at": info.job["completed_at"].as_f64().unwrap_or(exited_at),
                "log_dir": log_dir,
                "kept_image": kept_image,
                "kept_image_runtime": kept_image.as_ref().map(|_| kind.name()),
                "peak_mem_mb": peak_mb,
                "oom": oom,
                "cpu_avg_pct": cpu_avg_pct,
                "cpu_peak_pct": cpu_peak_pct,
            }),
        );
    }
    if oom {
        app.log("warn", "reap", &format!("{name} was OOM-killed"));
    }
    // If enrichment has not assigned a numeric job id yet, the retained tag
    // is still keyed by runner name and cannot be reconciled safely. The
    // enrichment task runs cleanup after attaching the parked outcome.
    if job_id.is_some() {
        run_cleanup(&app).await;
    }

    app.runners.lock().unwrap().remove(&name);
    let teardown_s = now() - exited_at;

    app.emit(
        "runner_reaped",
        json!({
            "runner": name,
            "repo": repo_cfg.repo,
            "exit_code": code,
            "ran_job": ran_job,
            "conclusion": info.job["conclusion"],
            "job_id": job_id,
            "decayed": info.decaying,
            "oom": oom,
            "teardown_s": teardown_s,
        }),
    );
    if ran_job {
        app.log(
            "info",
            "reap",
            &format!("{name} finished its job (exit {code}; {teardown_s:.0}s from container exit to reap)"),
        );
    } else {
        if !info.decaying {
            app.log(
                "warn",
                "reap",
                &format!("{name} exited without a job (exit {code})"),
            );
        }
        // A runner that never took a job leaves its JIT registration behind.
        if let Some(gh_id) = info.gh_runner_id {
            let _ = app.github.delete_runner(&repo_cfg.repo, gh_id).await;
        }
    }
}

async fn watch_logs(
    app: Arc<App>,
    name: String,
    kind: crate::config::RuntimeKind,
    container_id: String,
) {
    let Ok(mut lines) = kind.logs(&container_id) else {
        return;
    };
    while let Some(line) = lines.recv().await {
        let mut became_busy = false;
        let mut concluded: Option<(i64, String, f64)> = None;
        let mut released: Option<RepoConfig> = None;
        {
            let mut runners = app.runners.lock().unwrap();
            let Some(info) = runners.get_mut(&name) else {
                break;
            };
            info.push_log(line.clone());
            if let Some(caps) = RUNNING_JOB_RE.captures(&line) {
                // The runner prints each diagnostic both bare and timestamped.
                // A draining runner (preempted or exited) never takes a slot back.
                if info.state == RunnerState::Listening {
                    info.state = RunnerState::Busy;
                    info.busy_at = Some(line_time(&line, now()));
                    info.ran_job = true;
                    info.job = json!({"job_name": &caps["job"]});
                    became_busy = true;
                }
            } else if let Some(caps) = COMPLETED_RE.captures(&line) {
                if info.job["conclusion"].is_null() {
                    let conclusion = match &caps["result"] {
                        "Succeeded" => "success".to_string(),
                        "Failed" => "failure".to_string(),
                        "Canceled" => "cancelled".to_string(),
                        other => other.to_lowercase(),
                    };
                    // Never before the start: both come from the same clock, but a
                    // fallback to arrival time on one line only could cross them.
                    let completed_at = line_time(&line, now()).max(info.busy_at.unwrap_or(0.0));
                    info.job["conclusion"] = json!(conclusion);
                    info.job["completed_at"] = json!(completed_at);
                    if let Some(job_id) = info.job["job_id"].as_i64() {
                        concluded = Some((job_id, conclusion.clone(), completed_at));
                    }
                    app.log("info", "job", &format!("{name} job result: {conclusion}"));
                    if info.finish_job() {
                        released = Some(info.repo_cfg.clone());
                    }
                }
            }
        }
        if let Some(repo_cfg) = released {
            app.update_caffeinate();
            let app = app.clone();
            tokio::spawn(async move {
                tokio::join!(
                    top_up(&app, &repo_cfg),
                    follow_up_polls(&app, &repo_cfg, POLLS_AFTER_END_S)
                );
            });
        }
        if became_busy {
            let repo_cfg = app.runners.lock().unwrap()[&name].repo_cfg.clone();
            app.touch_job(&repo_cfg.repo);
            {
                let app = app.clone();
                tokio::spawn(async move {
                    follow_up_polls(&app, &repo_cfg, POLLS_AFTER_START_S).await;
                });
            }
            app.update_caffeinate();
            app.emit(
                "job_started",
                json!({
                    "runner": name,
                    "job_name": app.runners.lock().unwrap().get(&name).map(|i| i.job["job_name"].clone()),
                }),
            );
            app.log(
                "info",
                "job",
                &format!(
                    "{name} running: {}",
                    app.runners.lock().unwrap()[&name].job["job_name"]
                        .as_str()
                        .unwrap_or("?")
                ),
            );
            tokio::spawn(enrich_job(app.clone(), name.clone()));
        }
        if let Some((job_id, conclusion, completed_at)) = concluded {
            app.store
                .lock()
                .unwrap()
                .job_concluded(job_id, &conclusion, completed_at);
            app.emit(
                "job_result",
                json!({"runner": name, "job_id": job_id, "conclusion": conclusion}),
            );
        }
    }
}

/// A few REST lookups per busy transition, keyed to the runner name. Retries
/// past runner exit: a short job can be reaped before the jobs API ever
/// reported its runner_name, and its reap outcome waits in pending_outcomes.
async fn enrich_job(app: Arc<App>, name: String) {
    let (repo, busy_at) = {
        let runners = app.runners.lock().unwrap();
        let Some(info) = runners.get(&name) else {
            return;
        };
        (info.repo_cfg.repo.clone(), info.busy_at)
    };
    for attempt in 0..8 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(8)).await;
        }
        match app.github.find_job_by_runner(&repo, &name).await {
            Err(_) => return,
            Ok(None) => continue,
            Ok(Some(found)) => {
                {
                    let mut runners = app.runners.lock().unwrap();
                    if let Some(info) = runners.get_mut(&name) {
                        for key in [
                            "job_id",
                            "run_id",
                            "workflow",
                            "html_url",
                            "head_branch",
                            "head_sha",
                            "title",
                            "event",
                        ] {
                            info.job[key] = found[key].clone();
                        }
                        if info.job["job_name"].is_null() {
                            info.job["job_name"] = found["job_name"].clone();
                        }
                    }
                }
                let job_id = found["job_id"].as_i64();
                let pending = app.pending_outcomes.lock().unwrap().remove(&name);
                {
                    let store = app.store.lock().unwrap();
                    store.job_started(&found, &repo, &name, busy_at);
                    // The runner may already be reaped; apply its parked outcome.
                    if let (Some(id), Some(outcome)) = (job_id, pending.as_ref()) {
                        if let (Some(conclusion), Some(completed_at)) = (
                            outcome["conclusion"].as_str(),
                            outcome["completed_at"].as_f64(),
                        ) {
                            store.job_concluded(id, conclusion, completed_at);
                        }
                        store.set_job_artifacts(
                            id,
                            outcome["log_dir"].as_str(),
                            outcome["kept_image"].as_str(),
                            outcome["kept_image_runtime"].as_str(),
                        );
                        if outcome["peak_mem_mb"].as_f64().unwrap_or(0.0) > 0.0
                            || outcome["oom"].as_bool() == Some(true)
                            || outcome["cpu_avg_pct"].as_f64().is_some()
                        {
                            store.set_job_resources(
                                id,
                                outcome["peak_mem_mb"].as_f64().unwrap_or(0.0),
                                outcome["oom"].as_bool() == Some(true),
                                outcome["cpu_avg_pct"].as_f64(),
                                outcome["cpu_peak_pct"].as_f64(),
                            );
                        }
                    }
                }
                app.emit(
                    "job_enriched",
                    json!({
                        "runner": name,
                        "job_id": job_id,
                        "job_name": found["job_name"],
                        "html_url": found["html_url"],
                        "head_sha": found["head_sha"],
                    }),
                );
                if pending.is_some() {
                    run_cleanup(&app).await;
                }
                return;
            }
        }
    }
}

/// Idle listeners to scale down: per repo, the oldest listeners above the
/// current floor that have idled for longer than the repo's warm window.
/// Younger ones are left alone even above the floor — a burst-spawned
/// runner needs its grace to pick up the queued job it was started for.
fn decay_candidates(
    runners: &HashMap<String, RunnerInfo>,
    floors: &[(RepoConfig, u32)],
    ts: f64,
) -> Vec<String> {
    let mut out = Vec::new();
    for (rc, floor) in floors {
        let live = runners
            .values()
            .filter(|r| r.state.live() && r.repo_cfg.repo == rc.repo)
            .count() as u32;
        if live <= *floor {
            continue;
        }
        let decay_after = rc.warm_for_min as f64 * 60.0;
        let mut idle_old: Vec<(&String, f64)> = runners
            .iter()
            .filter(|(_, r)| {
                r.state == RunnerState::Listening
                    && !r.decaying
                    && r.repo_cfg.repo == rc.repo
                    && ts - r.created_at > decay_after
            })
            .map(|(n, r)| (n, r.created_at))
            .collect();
        idle_old.sort_by(|a, b| a.1.total_cmp(&b.1));
        out.extend(
            idle_old
                .into_iter()
                .take((live - floor) as usize)
                .map(|(n, _)| n.clone()),
        );
    }
    out
}

/// How long a draining runner's container may take to exit.
const DRAIN_TIMEOUT_S: f64 = 600.0;

fn drain_overdue(r: &RunnerInfo, ts: f64) -> bool {
    r.state == RunnerState::Draining
        && !r.exited
        && r.draining_since
            .is_some_and(|since| ts - since > DRAIN_TIMEOUT_S)
}

/// Local timers: wedged-job kill + daily runner-release staleness note.
async fn watchdog(app: Arc<App>) {
    let mut last_release_check = 0f64;
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let ts = now();
        // Otherwise a dockerd hold ends only at the next spawn attempt, and repos
        // whose listeners are refilled only when a runner exits could wait long
        // after the stall cleared.
        if DOCKERD_HOLDING.load(std::sync::atomic::Ordering::Relaxed) && dockerd_allows_spawn(&app)
        {
            for repo_cfg in app.config.repos.clone() {
                let app = app.clone();
                tokio::spawn(async move { top_up(&app, &repo_cfg).await });
            }
        }
        let monitors = app.config.monitors.clone();
        let mut monitor_alerts = Vec::new();
        {
            let mut runners = app.runners.lock().unwrap();
            for (name, runner) in runners
                .iter_mut()
                .filter(|(_, runner)| runner.state == RunnerState::Busy && runner.busy_at.is_some())
            {
                for monitor in &monitors {
                    let Some(duration_min) = monitor.duration_min else {
                        continue;
                    };
                    if runner.monitor_alerts.contains(&monitor.name)
                        || !crate::monitor::matches_scope(
                            monitor,
                            &runner.repo_cfg.repo,
                            &runner.job,
                        )
                        || ts - runner.busy_at.unwrap_or(ts) < (duration_min * 60) as f64
                    {
                        continue;
                    }
                    runner.monitor_alerts.insert(monitor.name.clone());
                    runner.retain_workspace |= monitor.retain_workspace;
                    monitor_alerts.push((
                        monitor.name.clone(),
                        name.clone(),
                        runner.repo_cfg.repo.clone(),
                        runner.job["job_id"].clone(),
                        duration_min,
                        monitor.retain_workspace,
                    ));
                }
            }
        }
        for (monitor, runner, repo, job_id, duration_min, retain_workspace) in monitor_alerts {
            app.log(
                "warn",
                "monitor",
                &format!("{monitor} matched {runner}: running longer than {duration_min}m"),
            );
            app.emit(
                "monitor_alert",
                json!({
                    "monitor": monitor,
                    "runner": runner,
                    "repo": repo,
                    "job_id": job_id,
                    "reasons": [format!("running longer than {duration_min}m")],
                    "retain_workspace": retain_workspace,
                }),
            );
        }
        let stuck: Vec<(String, crate::config::RuntimeKind, String)> = app
            .runners
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, r)| {
                r.state == RunnerState::Busy
                    && r.busy_at
                        .is_some_and(|b| ts - b > (r.repo_cfg.job_timeout_min * 60) as f64)
            })
            .map(|(n, r)| (n.clone(), r.repo_cfg.runtime, r.container_id.clone()))
            .collect();
        // A runner whose job ended but whose container never exits would
        // otherwise hold its cache lane forever.
        let stuck_draining: Vec<(String, crate::config::RuntimeKind, String)> = app
            .runners
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, r)| drain_overdue(r, ts))
            .map(|(n, r)| (n.clone(), r.repo_cfg.runtime, r.container_id.clone()))
            .collect();
        for (name, kind, container_id) in stuck_draining {
            app.log(
                "warn",
                "watchdog",
                &format!("{name} still running {DRAIN_TIMEOUT_S:.0}s after its job ended; killing"),
            );
            kind.kill(&container_id).await;
        }
        for (name, kind, container_id) in stuck {
            app.log(
                "error",
                "watchdog",
                &format!("{name} exceeded job timeout; killing"),
            );
            kind.kill(&container_id).await;
        }
        // Idle listeners above the floor decay once they've idled for the
        // warm window. The floor itself drops when the window closes, so
        // warm listeners go with it; a freshly burst-spawned runner keeps
        // its grace to pick up the queued job it was started for.
        let mut to_decay: Vec<(String, crate::config::RuntimeKind, String)> = Vec::new();
        {
            let floors: Vec<(RepoConfig, u32)> = app
                .config
                .repos
                .iter()
                .map(|rc| (rc.clone(), app.floor(rc)))
                .collect();
            let mut runners = app.runners.lock().unwrap();
            for name in decay_candidates(&runners, &floors, ts) {
                if let Some(info) = runners.get_mut(&name) {
                    info.decaying = true;
                    to_decay.push((name, info.repo_cfg.runtime, info.container_id.clone()));
                }
            }
        }
        for (name, kind, container_id) in to_decay {
            app.log(
                "info",
                "decay",
                &format!("{name} idle beyond the floor; scaling down"),
            );
            app.emit("decay", json!({"runner": name}));
            tokio::spawn(async move { kind.kill(&container_id).await });
        }
        if ts - last_release_check > 86_400.0 {
            last_release_check = ts;
            run_cleanup(&app).await;
            if let Ok(latest) = app.github.latest_runner_release().await {
                app.log(
                    "info",
                    "staleness",
                    &format!("latest actions/runner release: v{latest}"),
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "scheduler_tests.rs"]
mod tests;
