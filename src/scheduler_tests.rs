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
