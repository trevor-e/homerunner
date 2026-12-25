use super::*;
use std::path::{Path, PathBuf};
use std::sync::Barrier;

fn repo(name: &str, reserved: u32, max: u32) -> RepoConfig {
    warm_repo(name, reserved, 1, 30, max)
}

fn warm_repo(name: &str, reserved: u32, warm: u32, warm_for_min: u64, max: u32) -> RepoConfig {
    RepoConfig {
        repo: name.into(),
        runtime: crate::config::RuntimeKind::Docker,
        labels: vec!["self-hosted".into()],
        image: "runner:test".into(),
        reserved,
        warm,
        warm_for_min,
        max,
        job_timeout_min: 60,
        caffeinate: false,
        registry_mirror: None,
        docker_layer_cache: false,
        cpus: None,
        memory_gb: None,
        gpu: false,
        docker_tmpfs_gb: 0,
    }
}

fn app(repos: Vec<RepoConfig>, max_total_runners: u32) -> Arc<App> {
    let config = Config {
        dashboard_port: 0,
        max_total_runners,
        data_dir: PathBuf::from("/tmp/homerunner-tests-unused"),
        keep_failed_workspaces: 0,
        failed_workspaces_max_age_days: None,
        failed_workspaces_max_bytes: None,
        keep_job_logs: 10,
        job_logs_max_age_days: None,
        job_logs_max_bytes: None,
        job_history_days: 365,
        event_history_days: 7,
        service_log_max_bytes: 10 * 1024 * 1024,
        service_log_backups: 3,
        poll_interval_s: 30,
        docker_cache_max_age_days: 30,
        build_cache_max_gb: 25,
        min_available_memory_gb: 0,
        dockerd_stall_s: 0,
        lease_slice: None,
        auth_source: "env:HOMERUNNER_TEST_TOKEN".into(),
        python_versions: vec!["3.13".into()],
        node_version: "24".into(),
        rust_toolchains: vec!["stable".into()],
        cargo_tools: vec![],
        repos,
        monitors: vec![],
    };
    App::new(
        config,
        GitHub::new("env:HOMERUNNER_TEST_TOKEN"),
        Store::open(Path::new(":memory:")).unwrap(),
        None,
    )
}

#[test]
fn concurrent_reservations_never_exceed_global_cap() {
    let repo = repo("owner/project", 0, 20);
    let app = app(vec![repo.clone()], 3);
    let barrier = Arc::new(Barrier::new(17));
    let handles: Vec<_> = (0..16)
        .map(|i| {
            let app = app.clone();
            let repo = repo.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                app.reserve_runner(
                    format!("runner-{i}"),
                    RunnerInfo::new(repo, RunnerState::Starting, String::new()),
                )
            })
        })
        .collect();
    barrier.wait();

    let reserved = handles
        .into_iter()
        .map(|handle| usize::from(handle.join().unwrap()))
        .sum::<usize>();
    assert_eq!(reserved, 3);
    assert_eq!(app.live_count(None), 3);
}

#[test]
fn reservations_enforce_repo_and_global_caps() {
    let first = repo("owner/first", 0, 2);
    let second = repo("owner/second", 0, 2);
    let app = app(vec![first.clone(), second.clone()], 3);

    for i in 0..2 {
        assert!(app.reserve_runner(
            format!("first-{i}"),
            RunnerInfo::new(first.clone(), RunnerState::Starting, String::new()),
        ));
    }
    assert!(!app.reserve_runner(
        "first-overflow".into(),
        RunnerInfo::new(first.clone(), RunnerState::Starting, String::new()),
    ));
    assert!(app.reserve_runner(
        "second-0".into(),
        RunnerInfo::new(second.clone(), RunnerState::Starting, String::new()),
    ));
    assert!(!app.reserve_runner(
        "second-global-overflow".into(),
        RunnerInfo::new(second, RunnerState::Starting, String::new()),
    ));
}

#[test]
fn snapshot_reports_effective_capacity() {
    let app = app(
        vec![repo("owner/first", 0, 3), repo("owner/second", 0, 2)],
        4,
    );
    let snapshot = app.snapshot();

    assert_eq!(snapshot["capacity"], 4);
    assert_eq!(snapshot["max_total_runners"], 4);
}

#[test]
fn log_replay_resumes_after_last_event_id() {
    let mut runner = RunnerInfo::new(
        repo("owner/project", 0, 1),
        RunnerState::Listening,
        "container".into(),
    );
    for i in 1..=5 {
        runner.push_log(format!("line {i}"));
    }

    let (replay, mut live) = runner.subscribe_logs(3);
    assert_eq!(replay, vec![(4, "line 4".into()), (5, "line 5".into())]);

    runner.push_log("line 6".into());
    assert_eq!(live.try_recv().unwrap(), (6, "line 6".into()));
}

#[test]
fn log_replay_keeps_only_the_recent_window() {
    let mut runner = RunnerInfo::new(
        repo("owner/project", 0, 1),
        RunnerState::Listening,
        "container".into(),
    );
    for i in 1..=505 {
        runner.push_log(format!("line {i}"));
    }

    let (replay, _) = runner.subscribe_logs(0);
    assert_eq!(replay.len(), 500);
    assert_eq!(replay.first().unwrap(), &(6, "line 6".into()));
    assert_eq!(replay.last().unwrap(), &(505, "line 505".into()));
}

#[test]
fn cache_lanes_are_unique_for_concurrent_runners() {
    let mut cached = repo("owner/project", 0, 2);
    cached.docker_layer_cache = true;
    let app = app(vec![cached.clone()], 2);
    assert!(app.reserve_runner(
        "first".into(),
        RunnerInfo::new(cached.clone(), RunnerState::Starting, String::new()),
    ));
    assert!(app.reserve_runner(
        "second".into(),
        RunnerInfo::new(cached, RunnerState::Starting, String::new()),
    ));
    let runners = app.runners.lock().unwrap();
    assert_eq!(runners["first"].docker_cache_slot, Some(0));
    assert_eq!(runners["second"].docker_cache_slot, Some(1));
}

#[test]
fn cache_volume_names_do_not_collide_when_repo_slugs_do() {
    assert_ne!(
        cache_volume_name("owner-a/project", 0),
        cache_volume_name("owner/a-project", 0)
    );
    assert_eq!(
        cache_volume_name("owner/project", 1),
        cache_volume_name("owner/project", 1)
    );
}

fn listener(rc: &RepoConfig, created_at: f64) -> RunnerInfo {
    let mut info = RunnerInfo::new(rc.clone(), RunnerState::Listening, "c".into());
    info.created_at = created_at;
    info
}

#[test]
fn baseline_is_reserved_until_a_job_runs() {
    let rc = warm_repo("owner/project", 0, 1, 30, 2);
    let app = app(vec![rc.clone()], 4);
    assert_eq!(app.floor(&rc), 0);
    assert_eq!(app.warm_until(&rc), None);

    app.touch_job(&rc.repo);
    assert_eq!(app.floor(&rc), 1);
    let until = app.warm_until(&rc).unwrap();
    assert!((until - now() - 30.0 * 60.0).abs() < 2.0);
}

#[test]
fn warm_window_closes_after_warm_for_min() {
    let rc = warm_repo("owner/project", 0, 1, 30, 2);
    let app = app(vec![rc.clone()], 4);
    app.last_job_at
        .lock()
        .unwrap()
        .insert(rc.repo.clone(), now() - 31.0 * 60.0);
    assert_eq!(app.floor(&rc), 0);
    app.last_job_at
        .lock()
        .unwrap()
        .insert(rc.repo.clone(), now() - 29.0 * 60.0);
    assert_eq!(app.floor(&rc), 1);
}

#[test]
fn reserved_is_a_24_7_floor_and_never_undercut_by_warm() {
    let rc = warm_repo("owner/project", 2, 1, 30, 3);
    let app = app(vec![rc.clone()], 4);
    assert_eq!(app.floor(&rc), 2);
    app.touch_job(&rc.repo);
    assert_eq!(app.floor(&rc), 2);
    assert_eq!(
        app.warm_until(&rc),
        None,
        "warm <= reserved opens no window"
    );
}

#[test]
fn warm_zero_or_zero_minutes_means_never_warm() {
    for rc in [
        warm_repo("owner/project", 0, 0, 30, 1),
        warm_repo("owner/project", 0, 1, 0, 1),
    ] {
        let app = app(vec![rc.clone()], 4);
        app.touch_job(&rc.repo);
        assert_eq!(app.floor(&rc), 0);
    }
}

#[test]
fn decay_spares_young_runners_above_the_floor() {
    // A burst-spawned runner outside any warm window: floor 0, but it must
    // get its grace to pick up the queued job it was started for.
    let rc = warm_repo("owner/project", 0, 1, 30, 2);
    let ts = now();
    let mut runners = HashMap::new();
    runners.insert("young".to_string(), listener(&rc, ts - 20.0));
    assert!(decay_candidates(&runners, &[(rc.clone(), 0)], ts).is_empty());
}

#[test]
fn decay_takes_oldest_idle_beyond_floor_once_window_passes() {
    let rc = warm_repo("owner/project", 0, 1, 30, 3);
    let ts = now();
    let mut runners = HashMap::new();
    runners.insert("oldest".to_string(), listener(&rc, ts - 45.0 * 60.0));
    runners.insert("old".to_string(), listener(&rc, ts - 35.0 * 60.0));
    runners.insert("young".to_string(), listener(&rc, ts - 5.0 * 60.0));
    let mut busy = listener(&rc, ts - 40.0 * 60.0);
    busy.state = RunnerState::Busy;
    runners.insert("busy".to_string(), busy);

    // Window open (floor 1): 4 live, 3 above floor, but only the two aged
    // past the window are eligible; oldest first.
    let got = decay_candidates(&runners, &[(rc.clone(), 1)], ts);
    assert_eq!(got, vec!["oldest".to_string(), "old".to_string()]);

    // Window closed (floor 0): still just the aged ones; the young one keeps
    // its grace. A runner already marked decaying isn't re-picked.
    runners.get_mut("oldest").unwrap().decaying = true;
    let got = decay_candidates(&runners, &[(rc.clone(), 0)], ts);
    assert_eq!(got, vec!["old".to_string()]);

    // At or under the floor nothing decays.
    assert!(decay_candidates(&runners, &[(rc, 4)], ts).is_empty());
}

#[test]
fn reads_mem_available_from_meminfo() {
    let meminfo =
        "MemTotal:       61865984 kB\nMemFree:         8000000 kB\nMemAvailable:   12582912 kB\n";
    assert_eq!(
        crate::scheduler::parse_mem_available_gb(meminfo),
        Some(12.0)
    );
    assert_eq!(
        crate::scheduler::parse_mem_available_gb("MemTotal: 1 kB\n"),
        None
    );
}

#[test]
fn reads_full_io_stall_from_pressure_file() {
    let psi = "some avg10=91.95 avg60=78.31 avg300=57.22 total=21995849370\nfull avg10=46.22 avg60=38.59 avg300=40.96 total=15496818236\n";
    assert_eq!(crate::scheduler::parse_io_full_avg10(psi), Some(46.22));
    assert_eq!(
        crate::scheduler::parse_io_full_avg10("some avg10=1.00 avg60=0 avg300=0 total=1\n"),
        None
    );
}

fn cached_repo(name: &str, max: u32) -> RepoConfig {
    let mut rc = repo(name, 0, max);
    rc.docker_layer_cache = true;
    rc
}

fn starting(rc: &RepoConfig) -> RunnerInfo {
    RunnerInfo::new(rc.clone(), RunnerState::Starting, String::new())
}

#[test]
fn a_draining_runner_frees_its_slot_at_once() {
    // Teardown (post-mortem copy, workspace snapshot, removal) must never
    // hold a slot a queued job could use.
    let rc = repo("owner/project", 0, 2);
    let app = app(vec![rc.clone()], 2);
    assert!(app.reserve_runner("a".into(), starting(&rc)));
    assert!(app.reserve_runner("b".into(), starting(&rc)));
    assert!(!app.reserve_runner("c".into(), starting(&rc)));

    let released = app.release_slot("a", true).unwrap();
    assert_eq!(released.state, RunnerState::Draining);
    assert!(released.draining_since.is_some());
    assert_eq!(app.live_count(None), 1);
    assert!(app.reserve_runner("c".into(), starting(&rc)));
    assert!(app.release_slot("missing", true).is_none());
}

#[test]
fn a_cache_lane_stays_taken_until_the_container_exits() {
    let rc = cached_repo("owner/project", 2);
    let app = app(vec![rc.clone()], 4);
    assert!(app.reserve_runner("a".into(), starting(&rc)));
    assert!(app.reserve_runner("b".into(), starting(&rc)));

    // Stopping, not yet exited: its inner dockerd may still use lane 0.
    app.release_slot("a", false);
    assert!(!app.reserve_runner("c".into(), starting(&rc)));

    // Exited: the lane goes to the next runner, teardown or not.
    app.release_slot("a", true);
    assert!(app.reserve_runner("c".into(), starting(&rc)));
    assert_eq!(app.runners.lock().unwrap()["c"].docker_cache_slot, Some(0));
}

#[test]
fn snapshot_lists_draining_runners_apart_from_live_ones() {
    let rc = repo("owner/project", 0, 2);
    let app = app(vec![rc.clone()], 2);
    app.reserve_runner("a".into(), starting(&rc));
    app.release_slot("a", true);
    let snapshot = app.snapshot();
    assert_eq!(snapshot["runners"].as_array().unwrap().len(), 0);
    assert_eq!(snapshot["draining"][0]["name"], "a");
    assert_eq!(snapshot["repos"][0]["draining"], 1);
}

#[test]
fn burst_counts_starting_runners_and_respects_the_repo_max() {
    let rc = repo("owner/project", 0, 4);
    let other = repo("owner/other", 0, 4);
    let mut runners = HashMap::new();
    runners.insert("starting".to_string(), starting(&rc));
    runners.insert("idle".to_string(), listener(&rc, now()));
    let mut busy = listener(&rc, now());
    busy.state = RunnerState::Busy;
    runners.insert("busy".to_string(), busy);
    let mut draining = listener(&rc, now());
    draining.state = RunnerState::Draining;
    runners.insert("draining".to_string(), draining);
    runners.insert("other".to_string(), listener(&other, now()));

    // 5 queued, 2 runners about to take jobs: 3 short, but only 1 slot left
    // under max 4 (starting, idle and busy occupy; draining doesn't).
    assert_eq!(burst_need(&runners, &rc, 5), 1);
    assert_eq!(burst_need(&runners, &rc, 2), 0);

    // A listener being scaled down can't take a job.
    runners.get_mut("idle").unwrap().decaying = true;
    assert_eq!(burst_need(&runners, &rc, 2), 1);
}

#[test]
fn a_burst_that_starts_nothing_is_logged_once_per_change() {
    let app = app(vec![repo("owner/a", 0, 2)], 2);
    assert!(news_in_burst(&app, "owner/a", 3, 1, 0));
    assert!(!news_in_burst(&app, "owner/a", 3, 1, 0));
    assert!(news_in_burst(&app, "owner/a", 4, 1, 0));
    assert!(news_in_burst(&app, "owner/a", 4, 1, 1));
    assert!(news_in_burst(&app, "owner/a", 4, 1, 1));
    assert!(news_in_burst(&app, "owner/a", 4, 1, 0));
}

#[test]
fn preemption_takes_only_idle_listeners_of_repos_with_nothing_queued() {
    let needy = repo("owner/needy", 0, 5);
    let idle_repo = repo("owner/idle", 0, 2);
    let busy_repo = repo("owner/busy", 0, 2);
    let unpolled = repo("owner/unpolled", 0, 2);
    let ts = now();
    let mut runners = HashMap::new();
    runners.insert("needy-own".to_string(), listener(&needy, ts - 600.0));
    runners.insert("idle-old".to_string(), listener(&idle_repo, ts - 900.0));
    runners.insert("idle-new".to_string(), listener(&idle_repo, ts - 300.0));
    runners.insert("busy-repo".to_string(), listener(&busy_repo, ts - 900.0));
    runners.insert("unpolled".to_string(), listener(&unpolled, ts - 900.0));
    let queued: HashMap<String, u32> = [
        ("owner/needy".to_string(), 3),
        ("owner/idle".to_string(), 0),
        ("owner/busy".to_string(), 1),
    ]
    .into();

    // Oldest first, never the needy repo's own, a repo with queued jobs, or a
    // repo the poll couldn't read.
    assert_eq!(
        preemption_victims(&runners, "owner/needy", 1, &queued, 60.0, ts),
        vec!["idle-old".to_string()]
    );
    assert_eq!(
        preemption_victims(&runners, "owner/needy", 5, &queued, 60.0, ts),
        vec!["idle-old".to_string(), "idle-new".to_string()]
    );

    // A young listener keeps its grace; one already decaying isn't re-picked.
    runners.get_mut("idle-new").unwrap().created_at = ts - 10.0;
    runners.get_mut("idle-old").unwrap().decaying = true;
    assert!(preemption_victims(&runners, "owner/needy", 5, &queued, 60.0, ts).is_empty());
}

#[test]
fn preemption_never_undercuts_a_reserved_floor() {
    let floor = repo("owner/floor", 1, 3);
    let ts = now();
    let mut runners = HashMap::new();
    runners.insert("a".to_string(), listener(&floor, ts - 900.0));
    runners.insert("b".to_string(), listener(&floor, ts - 800.0));
    let queued: HashMap<String, u32> = [
        ("owner/needy".to_string(), 2),
        ("owner/floor".to_string(), 0),
    ]
    .into();
    assert_eq!(
        preemption_victims(&runners, "owner/needy", 2, &queued, 60.0, ts),
        vec!["a".to_string()]
    );
    // A busy runner counts toward the floor: both idle ones may go.
    let mut busy = listener(&floor, ts - 100.0);
    busy.state = RunnerState::Busy;
    runners.insert("busy".to_string(), busy);
    assert_eq!(
        preemption_victims(&runners, "owner/needy", 2, &queued, 60.0, ts).len(),
        2
    );
}

#[test]
fn a_finished_job_frees_its_slot_before_the_container_exits() {
    let rc = cached_repo("owner/project", 2);
    let app = app(vec![rc.clone()], 2);
    assert!(app.reserve_runner("a".into(), starting(&rc)));
    assert!(app.reserve_runner("b".into(), starting(&rc)));
    {
        let mut runners = app.runners.lock().unwrap();
        let a = runners.get_mut("a").unwrap();
        // Only a busy runner finishes a job.
        assert!(!a.finish_job());
        a.state = RunnerState::Busy;
        assert!(a.finish_job());
        assert_eq!(a.state, RunnerState::Draining);
        assert!(!a.finish_job(), "finishing twice is a no-op");
    }
    // The slot is free, but the container still mounts lane 0.
    assert_eq!(app.live_count(None), 1);
    assert!(!app.reserve_runner("c".into(), starting(&rc)));
    app.release_slot("a", true);
    assert!(app.reserve_runner("c".into(), starting(&rc)));
}

#[test]
fn a_draining_container_that_never_exits_is_overdue() {
    let rc = repo("owner/project", 0, 2);
    let ts = now();
    let mut info = listener(&rc, ts - 3600.0);
    info.state = RunnerState::Draining;
    info.draining_since = Some(ts - DRAIN_TIMEOUT_S - 1.0);
    assert!(drain_overdue(&info, ts));
    info.exited = true;
    assert!(!drain_overdue(&info, ts));
    info.exited = false;
    info.draining_since = Some(ts - 30.0);
    assert!(!drain_overdue(&info, ts));
}

#[test]
fn job_lines_are_timed_by_the_runner_timestamp() {
    let now = 1_797_316_000.0;
    // Both forms the runner prints: the diag line wrapping the console line, and bare.
    let wrapped = "[RUNNER 2026-12-15 06:24:43Z INFO Terminal] WRITE LINE: \
                   2026-12-15 06:24:43Z: Job deploy-window completed with result: Succeeded";
    assert_eq!(line_time(wrapped, now), 1_797_315_883.0);
    let bare = "2026-12-15 06:24:43Z: Job deploy-window completed with result: Succeeded";
    assert_eq!(line_time(bare, now), 1_797_315_883.0);
    let start = "2026-12-15 06:23:07Z: Running job: deploy-window";
    assert_eq!(line_time(start, now), 1_797_315_787.0);
    // No timestamp, one in the future, or one an hour off: when the line arrived.
    assert_eq!(line_time("Job x completed with result: Failed", now), now);
    assert_eq!(line_time(bare, 1_797_315_000.0), 1_797_315_000.0);
    assert_eq!(line_time(bare, now + 7_200.0), now + 7_200.0);
}

#[test]
fn runners_just_started_count_for_the_memory_they_will_use() {
    const GB: u64 = 1024 * 1024 * 1024;
    let heavy = repo("owner/heavy", 0, 5);
    let mut app = app(vec![heavy.clone()], 8);
    Arc::get_mut(&mut app)
        .unwrap()
        .config
        .min_available_memory_gb = 1;
    {
        let store = app.store.lock().unwrap();
        for (id, peak_gb) in [(1, 2.0), (2, 6.0)] {
            store.job_started(
                &json!({"job_id": id}),
                "owner/heavy",
                "old",
                Some(id as f64),
            );
            store.set_job_resources(id, peak_gb * 1024.0, false, None, None);
        }
    }
    let add = |name: &str, state, used_gb, age_s| {
        let mut info = RunnerInfo::new(heavy.clone(), state, String::new());
        info.mem_bytes = used_gb * GB;
        info.created_at -= age_s;
        app.runners.lock().unwrap().insert(name.into(), info);
    };
    add("starting", RunnerState::Starting, 0, 0.0); // the average, 4 GB, still to come
    add("busy", RunnerState::Busy, 1, 300.0); // 3 GB
    add("grown", RunnerState::Busy, 9, 300.0); // nothing more
    add("idle", RunnerState::Listening, 0, 300.0); // no job on its way
    add("done", RunnerState::Draining, 0, 300.0);
    assert!((memory_still_to_come_gb(&app) - 7.0).abs() < 1e-6);

    // More still to come than any host has: no new runner, whatever is free now.
    app.store
        .lock()
        .unwrap()
        .set_job_resources(2, 1e9, false, None, None);
    assert_eq!(
        memory_allows_spawn(&app),
        host_memory_available_gb().is_none()
    );
}
