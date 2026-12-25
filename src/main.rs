mod agent;
mod cleanup;
mod config;
mod github;
mod image;
mod lease;
mod log_search;
mod logging;
mod mcp;
mod monitor;
mod runtime;
mod scheduler;
mod store;
#[cfg(test)]
mod test_support;
mod web;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::Command as StdCommand;

const PLIST_LABEL: &str = "dev.highstorm.homerunner";

#[derive(Parser)]
#[command(
    name = "homerunner",
    version,
    about = "Ephemeral self-hosted GitHub Actions runners, spawned on demand"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
    /// Path to config.toml
    #[arg(long, global = true)]
    config: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Supervisor + dashboard in the foreground
    Run,
    /// One-shot pool/runner summary from the dashboard API
    Status,
    /// Token, runtime, image, and per-repo access checks
    Doctor,
    /// Write + bootstrap the launchd agent
    Install,
    /// Recent jobs from the local journal
    Jobs {
        #[arg(long)]
        json: bool,
        /// Max jobs to show
        #[arg(short = 'n', long, default_value = "20")]
        limit: u32,
    },
    /// Cross-run duration, reliability, and resource analytics
    Analytics {
        /// Restrict to one owner/repo
        #[arg(long)]
        repo: Option<String>,
        /// Restrict to one workflow name
        #[arg(long)]
        workflow: Option<String>,
        /// Restrict to one exact job name
        #[arg(long)]
        job_name: Option<String>,
        /// Lookback window such as 24h, 7d, 4w, or all
        #[arg(long, default_value = "30d")]
        since: String,
        #[arg(long)]
        json: bool,
    },
    /// Correct journal job end times from GitHub's (rows recorded before the
    /// journal stamped a job's end at its result line, so analytics overstated
    /// durations). Rewrites `completed_at` only where GitHub's is earlier.
    RepairDurations {
        /// Lookback window such as 7d, 4w, or all
        #[arg(long, default_value = "30d")]
        since: String,
        /// Show what would change without writing the journal
        #[arg(long)]
        dry_run: bool,
    },
    /// Captured step logs for a job (id, 'latest', or 'latest-failed')
    Logs { job: Option<String> },
    /// Search retained logs across jobs, with metadata and step filters
    Search {
        /// Text, quoted phrase, or filters such as repo:, branch:, step:, level:
        query: String,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        workflow: Option<String>,
        #[arg(long)]
        job_name: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        step: Option<String>,
        #[arg(long)]
        level: Option<String>,
        #[arg(long, default_value = "30d")]
        since: String,
        #[arg(short = 'n', long, default_value = "100")]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Detected step boundaries and error counts for one captured job
    Steps {
        job: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Failure digest for a job (default: most recent failed job)
    Why {
        job: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Open a shell inside a kept failed-job workspace, or run one command
    /// in it: `exec [job] -- <cmd>...`
    Exec {
        job: Option<String>,
        /// Command to run non-interactively (no TTY needed); default is an
        /// interactive shell
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// Attach to a live runner (name, job id, or 'latest'), or run one command
    /// in it: `live [target] -- <cmd>...`
    Live {
        target: Option<String>,
        /// Command to run non-interactively; default is an interactive shell
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// Give a project a bigger share of the CPU for a while, in CI and in its local
    /// builds; without a project, list the current leases
    Lease {
        /// Repo name, with or without its owner
        project: Option<String>,
        /// How many shares: busy projects without a lease have one each (2-10)
        #[arg(long, default_value_t = 3)]
        share: u32,
        /// How long, at most 12h; asking again replaces the lease
        #[arg(long = "for", default_value = "2h")]
        length: String,
        /// What it's for, shown in the list
        #[arg(long)]
        note: Option<String>,
        /// End the project's lease now
        #[arg(long)]
        end: bool,
    },
    /// Follow the live event stream (typed JSON with --json, NDJSON)
    Events {
        #[arg(long)]
        json: bool,
    },
    /// Serve runner state as MCP tools over stdio
    Mcp,
    /// One-time setup: write config, build the runner image, check access
    Init {
        /// Repo(s) to serve, e.g. --repo you/yourrepo (repeatable)
        #[arg(long)]
        repo: Vec<String>,
        /// Rebuild the runner image even if it already exists
        #[arg(long)]
        rebuild: bool,
    },
    /// (Re)build the runner image from the embedded Dockerfile
    BuildImage,
    /// Reconcile and prune retained logs, images, events, and job history
    Gc {
        /// Show what would change without deleting or updating anything
        #[arg(long)]
        dry_run: bool,
        /// Emit the cleanup report as JSON
        #[arg(long)]
        json: bool,
    },
}

fn config_path(cli: &Cli) -> PathBuf {
    cli.config
        .clone()
        .unwrap_or_else(|| config::expand_tilde("~/.config/homerunner/config.toml"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let path = config_path(&cli);

    if let Cmd::Install = cli.command {
        return install(&path);
    }

    if let Cmd::Init { repo, rebuild } = &cli.command {
        return init(&path, repo, *rebuild).await;
    }

    let cfg = config::load(&path)?;
    match cli.command {
        Cmd::Run => run(cfg).await,
        Cmd::Status => status(cfg).await,
        Cmd::Lease {
            project,
            share,
            length,
            note,
            end,
        } => {
            let store = store::Store::open(&cfg.db_path())?;
            match project {
                Some(project) if end => {
                    let project = lease::project_name(&project)?;
                    if store.end_lease(&project)? {
                        println!("{project}: lease ended");
                    } else {
                        println!("{project} has no lease");
                    }
                }
                Some(project) => {
                    store.put_lease(&lease::new_lease(&project, share, &length, note)?)?
                }
                None => {}
            }
            print_leases(&store.leases());
            Ok(())
        }
        Cmd::Doctor => doctor(cfg).await,
        Cmd::BuildImage => build_image(
            &default_image(&cfg),
            cfg.repos
                .first()
                .map(|rc| rc.runtime)
                .unwrap_or(config::RuntimeKind::Docker),
            &cfg,
        ),
        Cmd::Gc { dry_run, json } => {
            let store = if dry_run {
                store::Store::open_readonly(&cfg.db_path())?
            } else {
                store::Store::open(&cfg.db_path())?
            };
            let store = std::sync::Mutex::new(store);
            let report = cleanup::run(&cfg, &store, dry_run).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for action in &report.actions {
                    println!("{action}");
                }
                for error in &report.errors {
                    eprintln!("warning: {error}");
                }
                println!("{}", report.summary());
            }
            if report.errors.is_empty() {
                Ok(())
            } else {
                anyhow::bail!("cleanup completed with {} error(s)", report.errors.len())
            }
        }
        Cmd::Jobs { json, limit } => {
            let store = store::Store::open_readonly(&cfg.db_path())?;
            let jobs = store.recent_jobs(limit);
            if json {
                println!("{}", serde_json::to_string_pretty(&jobs)?);
            } else {
                print!("{}", agent::jobs_table(&jobs));
            }
            Ok(())
        }
        Cmd::Analytics {
            repo,
            workflow,
            job_name,
            since,
            json,
        } => {
            let store = store::Store::open_readonly(&cfg.db_path())?;
            let report = agent::analytics(
                &store,
                &agent::AnalyticsQuery {
                    repo,
                    workflow,
                    job_name,
                    since: Some(since),
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", agent::analytics_text(&report));
            }
            Ok(())
        }
        Cmd::RepairDurations { since, dry_run } => {
            let store = if dry_run {
                store::Store::open_readonly(&cfg.db_path())?
            } else {
                store::Store::open(&cfg.db_path())?
            };
            let github = github::GitHub::new(&cfg.auth_source);
            let fixes = agent::repair_durations(&store, &github, &since, dry_run).await?;
            for fix in &fixes {
                println!(
                    "{}: ends {:.0}s earlier",
                    fix.job_id,
                    fix.journal - fix.github
                );
            }
            let verb = if dry_run {
                "would correct"
            } else {
                "corrected"
            };
            println!("{verb} {} job end time(s)", fixes.len());
            Ok(())
        }
        Cmd::Logs { job } => {
            let store = store::Store::open_readonly(&cfg.db_path())?;
            let job = agent::resolve_job(&store, job.as_deref(), false)?;
            print!("{}", agent::read_worker_logs(&job)?);
            Ok(())
        }
        Cmd::Search {
            query,
            repo,
            workflow,
            job_name,
            branch,
            step,
            level,
            since,
            limit,
            json,
        } => {
            let store = store::Store::open_readonly(&cfg.db_path())?;
            let report = log_search::search(
                &store,
                &log_search::SearchQuery {
                    q: Some(query),
                    repo,
                    workflow,
                    job_name,
                    branch,
                    step,
                    level,
                    since: Some(since),
                    limit: Some(limit),
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", log_search::search_text(&report));
            }
            Ok(())
        }
        Cmd::Steps { job, json } => {
            let store = store::Store::open_readonly(&cfg.db_path())?;
            let job = agent::resolve_job(&store, job.as_deref(), false)?;
            let report = log_search::steps(&job)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", log_search::steps_text(&report));
            }
            Ok(())
        }
        Cmd::Why { job, json } => {
            let store = store::Store::open_readonly(&cfg.db_path())?;
            let digest = agent::why(&store, job.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&digest)?);
            } else {
                print!("{}", agent::why_text(&digest));
            }
            Ok(())
        }
        Cmd::Exec { job, cmd } => {
            let store = store::Store::open_readonly(&cfg.db_path())?;
            let job = agent::resolve_job(&store, job.as_deref(), true)?;
            let image = job["kept_image"].as_str().context(
                "no kept workspace for this job (only failed jobs are kept, per keep_failed_workspaces)",
            )?;
            let mut docker = StdCommand::new("docker");
            docker.args(["run", "--rm"]);
            match cmd.split_first() {
                // Kept images carry ENTRYPOINT /bin/bash — bare `run -it` is a shell.
                None => {
                    docker.args(["-it", image]);
                }
                Some((prog, rest)) => {
                    docker.args(["--entrypoint", prog, image]).args(rest);
                }
            }
            replace_with_command(docker)
        }
        Cmd::Live { target, cmd } => live_exec(&cfg, target.as_deref(), &cmd).await,
        Cmd::Events { json } => events_cli(cfg, json).await,
        Cmd::Mcp => mcp::serve(cfg).await,
        Cmd::Install | Cmd::Init { .. } => unreachable!(),
    }
}

/// Tail the supervisor's SSE feed; one event per line (NDJSON with --json).
async fn events_cli(cfg: config::Config, json_mode: bool) -> Result<()> {
    use futures::StreamExt;
    let url = format!("http://127.0.0.1:{}/events", cfg.dashboard_port);
    let resp = reqwest::get(&url)
        .await
        .context("supervisor not running (dashboard unreachable)")?;
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    while let Some(chunk) = stream.next().await {
        buf.push_str(&String::from_utf8_lossy(&chunk?));
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].trim().to_string();
            buf.drain(..=pos);
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            if json_mode {
                println!("{data}");
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
            match v["kind"].as_str().unwrap_or("") {
                "stats" => {} // too chatty for human mode
                "log" => println!(
                    "[{}] {}",
                    v["source"].as_str().unwrap_or(""),
                    v["msg"].as_str().unwrap_or("")
                ),
                kind => {
                    let fields = v
                        .as_object()
                        .map(|o| {
                            o.iter()
                                .filter(|(k, _)| *k != "kind" && *k != "ts")
                                .map(|(k, val)| format!("{k}={val}"))
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_default();
                    println!("{kind}: {fields}");
                }
            }
        }
    }
    Ok(())
}

fn default_image(cfg: &config::Config) -> String {
    cfg.repos
        .first()
        .map(|rc| rc.image.clone())
        .unwrap_or_else(|| image::DEFAULT_IMAGE.into())
}

fn image_exists(image: &str, runtime: config::RuntimeKind) -> bool {
    let cli = match runtime {
        config::RuntimeKind::Docker => "docker",
        config::RuntimeKind::AppleContainer => "container",
    };
    StdCommand::new(cli)
        .args(["image", "inspect", image])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Build the runner image from the Dockerfile + entrypoint embedded in the
/// binary, so a fresh machine needs nothing but this executable and a
/// container runtime. The builder CLI follows the runtime: `docker build`
/// or apple/container's `container build`.
fn build_image(image: &str, runtime: config::RuntimeKind, cfg: &config::Config) -> Result<()> {
    let builder = match runtime {
        config::RuntimeKind::Docker => "docker",
        config::RuntimeKind::AppleContainer => "container",
    };
    let dir = std::env::temp_dir().join(format!("homerunner-image-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("Dockerfile"),
        include_str!("../images/runner/Dockerfile"),
    )?;
    std::fs::write(
        dir.join("entrypoint.sh"),
        include_str!("../images/runner/entrypoint.sh"),
    )?;
    std::fs::write(
        dir.join("build-cache.py"),
        include_str!("../images/runner/build-cache.py"),
    )?;
    std::fs::write(
        dir.join("job-completed.sh"),
        include_str!("../images/runner/job-completed.sh"),
    )?;
    let pulled = StdCommand::new(builder)
        .args(["image", "pull", image::LATEST_RUNNER])
        .status()
        .with_context(|| format!("failed to run `{builder}` — is the runtime running?"))?;
    anyhow::ensure!(pulled.success(), "{builder} image pull failed");
    // So the daily runner update (image.rs) knows this image already has it.
    let mut label = Vec::new();
    if runtime == config::RuntimeKind::Docker {
        let out = StdCommand::new(builder)
            .args([
                "image",
                "inspect",
                "--format",
                "{{.Id}}",
                image::LATEST_RUNNER,
            ])
            .output()?;
        label.push("--label".to_string());
        label.push(format!(
            "{}={}",
            image::RUNNER_SOURCE_LABEL,
            String::from_utf8_lossy(&out.stdout).trim()
        ));
    }
    println!("building {image} via `{builder} build` (first build downloads the base image; takes a few minutes)");
    let status = StdCommand::new(builder)
        .args([
            "build",
            "--build-arg",
            &format!("PYTHON_VERSIONS={}", cfg.python_versions.join(" ")),
            "--build-arg",
            &format!("NODE_VERSION={}", cfg.node_version),
            "--build-arg",
            &format!("RUST_TOOLCHAINS={}", cfg.rust_toolchains.join(" ")),
            "--build-arg",
            &format!("CARGO_TOOLS={}", cfg.cargo_tools.join(";")),
        ])
        .args(&label)
        .args(["-t", image, "."])
        .current_dir(&dir)
        .status()
        .with_context(|| format!("failed to run `{builder} build` — is the runtime running?"))?;
    let _ = std::fs::remove_dir_all(&dir);
    anyhow::ensure!(status.success(), "{builder} build failed");
    Ok(())
}

async fn init(path: &std::path::Path, repos: &[String], rebuild: bool) -> Result<()> {
    if path.exists() {
        println!(
            "config: {} (already exists, leaving it alone)",
            path.display()
        );
    } else {
        anyhow::ensure!(
            !repos.is_empty(),
            "no config at {} — pass at least one --repo owner/name to create it",
            path.display()
        );
        for repo in repos {
            anyhow::ensure!(repo.contains('/'), "--repo must be owner/name, got: {repo}");
        }
        // Apple Silicon gets the VM-per-job runtime. Other platforms use Docker.
        let (runtime, arch) = platform_defaults(std::env::consts::OS, std::env::consts::ARCH);
        let repo_blocks: String = repos
            .iter()
            .map(|repo| format!("\n[[repos]]\nrepo = \"{repo}\"\nmax = 2\n"))
            .collect();
        let config_body = format!(
            "[toolchains]\npython = \"3.13.1\"\nnode = \"24.14.0\"\n\n[defaults]\nruntime = \"{runtime}\"\nlabels = [\"self-hosted\", \"linux\", \"{arch}\"]\n\
             # Idle baseline is no containers. After a job, `warm` listeners stay up for\n\
             # `warm_for_min` (push-latency pickups), then decay. `reserved` listeners\n\
             # (default 0) stay up 24/7 instead.\n\
             warm = 1\nwarm_for_min = 30\n{repo_blocks}"
        );
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(path, config_body)?;
        println!("config: wrote {}", path.display());
    }

    let cfg = config::load(path)?;
    let image = default_image(&cfg);
    let runtime = cfg
        .repos
        .first()
        .map(|rc| rc.runtime)
        .unwrap_or(config::RuntimeKind::Docker);
    if rebuild || !image_exists(&image, runtime) {
        build_image(&image, runtime, &cfg)?;
    } else {
        println!("image {image}: already built (--rebuild to force)");
    }

    doctor(cfg).await?;
    if cfg!(target_os = "macos") {
        println!(
            "\nready — `homerunner install` for the launchd agent, or `homerunner run` for foreground"
        );
    } else {
        println!("\nready — run `homerunner run` in the foreground");
    }
    Ok(())
}

async fn run(cfg: config::Config) -> Result<()> {
    let github = github::GitHub::new(&cfg.auth_source);
    let store = store::Store::open(&cfg.db_path())?;
    let port = cfg.dashboard_port;
    let app = scheduler::App::new(cfg, github, store, logging::from_environment());

    scheduler::start(app.clone()).await;
    tokio::spawn(image::keep_runner_current(app.clone()));

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| {
            format!("dashboard port {port} unavailable (another supervisor running?)")
        })?;
    app.log(
        "info",
        "web",
        &format!("dashboard on http://127.0.0.1:{port}"),
    );
    axum::serve(listener, web::router(app)).await?;
    Ok(())
}

fn print_leases(leases: &[lease::Lease]) {
    let ts = store::now();
    let active: Vec<_> = leases.iter().filter(|l| l.expires_at > ts).collect();
    if active.is_empty() {
        println!("no CPU leases: busy projects split the CPU evenly");
    }
    for lease in active {
        println!(
            "{}: {}x CPU for another {:.0}m{}",
            lease.project,
            lease.share,
            ((lease.expires_at - ts) / 60.0).ceil(),
            lease
                .note
                .as_deref()
                .map(|note| format!(" ({note})"))
                .unwrap_or_default()
        );
    }
}

async fn status(cfg: config::Config) -> Result<()> {
    let url = format!("http://127.0.0.1:{}/api/state", cfg.dashboard_port);
    let resp = reqwest::Client::new()
        .get(&url)
        .timeout(std::time::Duration::from_secs(3))
        .send()
        .await;
    let Ok(resp) = resp else {
        println!("supervisor not running (dashboard unreachable)");
        std::process::exit(1);
    };
    let data: serde_json::Value = resp.json().await?;
    for repo in data["repos"].as_array().into_iter().flatten() {
        let window = match repo["warm_until"].as_f64() {
            Some(until) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs_f64();
                format!(", warm for {}m", ((until - now) / 60.0).ceil().max(0.0))
            }
            None => String::new(),
        };
        println!(
            "{}: {} live (floor {}, reserved {}, warm {} x{}m, max {}, {}{})",
            repo["repo"].as_str().unwrap_or("?"),
            repo["live"],
            repo["floor"],
            repo["reserved"],
            repo["warm"],
            repo["warm_for_min"],
            repo["max"],
            repo["runtime"].as_str().unwrap_or("?"),
            window,
        );
    }
    for lease in data["leases"].as_array().into_iter().flatten() {
        println!(
            "lease: {} has {}x CPU for another {:.0}m",
            lease["project"].as_str().unwrap_or("?"),
            lease["share"],
            ((lease["expires_at"].as_f64().unwrap_or(0.0) - store::now()) / 60.0).ceil(),
        );
    }
    for r in data["runners"].as_array().into_iter().flatten() {
        let job = r["job"]["job_name"].as_str().unwrap_or("");
        let suffix = if job.is_empty() {
            String::new()
        } else {
            format!("  {job}")
        };
        println!(
            "  {}  {}{}",
            r["name"].as_str().unwrap_or("?"),
            r["state"].as_str().unwrap_or("?"),
            suffix
        );
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    for r in data["draining"].as_array().into_iter().flatten() {
        let since = r["draining_since"]
            .as_f64()
            .map(|t| format!(" for {:.0}s", now - t))
            .unwrap_or_default();
        println!(
            "  {}  draining{since} (holds no slot)  {}",
            r["name"].as_str().unwrap_or("?"),
            r["job"]["job_name"].as_str().unwrap_or(""),
        );
    }
    if let Some(degraded) = data["degraded"].as_object() {
        for (name, reason) in degraded {
            println!("DEGRADED {name}: {}", reason.as_str().unwrap_or("?"));
        }
    }
    Ok(())
}

async fn live_exec(cfg: &config::Config, target: Option<&str>, cmd: &[String]) -> Result<()> {
    let url = format!("http://127.0.0.1:{}/api/state", cfg.dashboard_port);
    let data: serde_json::Value = reqwest::Client::new()
        .get(&url)
        .timeout(std::time::Duration::from_secs(3))
        .send()
        .await
        .context("supervisor not running (dashboard unreachable)")?
        .error_for_status()?
        .json()
        .await?;
    let runner = resolve_live_runner(&data, target)?;
    let runtime = runner["runtime"]
        .as_str()
        .context("supervisor did not report the runner runtime")?;
    let container = runner["container_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("runner is still starting; try again in a moment")?;
    let cli = match runtime {
        "docker" => "docker",
        "apple-container" => "container",
        other => anyhow::bail!("unsupported runner runtime: {other}"),
    };
    let mut command = StdCommand::new(cli);
    command.arg("exec");
    match cmd.split_first() {
        None => {
            command.args(["-it", container, "/bin/bash"]);
        }
        Some((program, args)) => {
            command.arg(container).arg(program).args(args);
        }
    }
    replace_with_command(command)
}

fn resolve_live_runner<'a>(
    state: &'a serde_json::Value,
    target: Option<&str>,
) -> Result<&'a serde_json::Value> {
    let runners = state["runners"]
        .as_array()
        .context("invalid supervisor response: runners missing")?;
    let selected = match target.filter(|value| *value != "latest") {
        Some(value) => runners.iter().find(|runner| {
            runner["name"].as_str() == Some(value)
                || runner["job"]["job_id"]
                    .as_i64()
                    .is_some_and(|id| id.to_string() == value)
        }),
        None => runners
            .iter()
            .filter(|runner| runner["busy_at"].is_number())
            .max_by(|left, right| {
                left["busy_at"]
                    .as_f64()
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&right["busy_at"].as_f64().unwrap_or(f64::NEG_INFINITY))
            }),
    };
    selected.with_context(|| match target.filter(|value| *value != "latest") {
        Some(value) => format!("no live runner or job matches {value:?}"),
        None => "no busy live runners; pass a listening runner name explicitly".to_string(),
    })
}

async fn doctor(cfg: config::Config) -> Result<()> {
    let mut ok = true;

    let mut kinds: Vec<_> = cfg.repos.iter().map(|rc| rc.runtime).collect();
    kinds.dedup();
    for kind in kinds {
        match kind.available().await {
            None => println!("runtime {}: ok", kind.name()),
            Some(reason) => {
                println!("runtime {}: {reason}", kind.name());
                ok = false;
            }
        }
    }

    let github = github::GitHub::new(&cfg.auth_source);
    match github.rate_limit().await {
        Ok(core) => {
            println!(
                "github token: ok ({}/{} requests remaining)",
                core["remaining"], core["limit"]
            );
            for rc in &cfg.repos {
                match github.list_runners(&rc.repo).await {
                    Ok(runners) => println!(
                        "repo {}: ok ({} registered runner(s))",
                        rc.repo,
                        runners.len()
                    ),
                    Err(e) => {
                        println!("repo {}: FAIL {e}", rc.repo);
                        ok = false;
                    }
                }
            }
        }
        Err(e) => {
            println!("github token: FAIL {e}");
            ok = false;
        }
    }

    let mut images: Vec<_> = cfg
        .repos
        .iter()
        .filter(|rc| rc.runtime == config::RuntimeKind::Docker)
        .map(|rc| rc.image.clone())
        .collect();
    images.dedup();
    for image in images {
        let found = StdCommand::new("docker")
            .args(["image", "inspect", &image])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        println!(
            "image {image}: {}",
            if found {
                "ok"
            } else {
                "MISSING (homerunner build-image)"
            }
        );
        ok = ok && found;
    }

    if !ok {
        std::process::exit(1);
    }
    Ok(())
}

fn platform_defaults(os: &str, arch: &str) -> (&'static str, &'static str) {
    let runner_arch = if arch == "aarch64" { "arm64" } else { "x64" };
    let runtime = if os == "macos" && arch == "aarch64" {
        "apple-container"
    } else {
        "docker"
    };
    (runtime, runner_arch)
}

#[cfg(unix)]
fn replace_with_command(mut command: StdCommand) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let err = command.exec();
    anyhow::bail!("container command failed: {err}")
}

#[cfg(windows)]
fn replace_with_command(mut command: StdCommand) -> Result<()> {
    let status = command
        .status()
        .context("failed to run container command")?;
    anyhow::ensure!(status.success(), "container command exited with {status}");
    Ok(())
}

#[cfg(target_os = "macos")]
fn install(config_path: &std::path::Path) -> Result<()> {
    let exe = std::env::current_exe()?;
    let log_dir = config::expand_tilde("~/Library/Logs/homerunner");
    std::fs::create_dir_all(&log_dir)?;
    let cfg = config::load(config_path)?;
    let plist_path = config::expand_tilde(&format!("~/Library/LaunchAgents/{PLIST_LABEL}.plist"));

    // launchd's PATH is bare; docker + gh live in /usr/local/bin + /opt/homebrew/bin.
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{PLIST_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>run</string>
    <string>--config</string>
    <string>{config}</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <!-- Background: the supervisor yields CPU/IO to whatever the machine is
       really for. Jobs run inside the container runtime, not under launchd's
       throttle. -->
  <key>ProcessType</key><string>Background</string>
  <key>LowPriorityIO</key><true/>
  <key>StandardOutPath</key><string>/dev/null</string>
  <key>StandardErrorPath</key><string>{log}</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key><string>/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
    <key>HOMERUNNER_LOG_FILE</key><string>{log}</string>
    <key>HOMERUNNER_LOG_MAX_BYTES</key><string>{log_max}</string>
    <key>HOMERUNNER_LOG_BACKUPS</key><string>{log_backups}</string>
  </dict>
</dict>
</plist>
"#,
        exe = exe.display(),
        config = config_path.display(),
        log = log_dir.join("homerunner.log").display(),
        log_max = cfg.service_log_max_bytes,
        log_backups = cfg.service_log_backups,
    );
    std::fs::write(&plist_path, plist)?;

    let uid = StdCommand::new("id").arg("-u").output()?;
    let uid = String::from_utf8_lossy(&uid.stdout).trim().to_string();
    let _ = StdCommand::new("launchctl")
        .args(["bootout", &format!("gui/{uid}/{PLIST_LABEL}")])
        .output();
    let status = StdCommand::new("launchctl")
        .args([
            "bootstrap",
            &format!("gui/{uid}"),
            &plist_path.to_string_lossy(),
        ])
        .status()?;
    anyhow::ensure!(status.success(), "launchctl bootstrap failed");
    println!("installed + started {PLIST_LABEL}");
    println!("logs: {}", log_dir.join("homerunner.log").display());
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn install(_config_path: &std::path::Path) -> Result<()> {
    anyhow::bail!(
        "automatic service installation is currently supported only on macOS; run `homerunner run` in the foreground"
    )
}

#[cfg(test)]
mod platform_tests {
    use super::platform_defaults;

    #[test]
    fn chooses_platform_defaults() {
        assert_eq!(
            platform_defaults("macos", "aarch64"),
            ("apple-container", "arm64")
        );
        assert_eq!(platform_defaults("macos", "x86_64"), ("docker", "x64"));
        assert_eq!(platform_defaults("windows", "x86_64"), ("docker", "x64"));
        assert_eq!(platform_defaults("windows", "aarch64"), ("docker", "arm64"));
    }
}

#[cfg(test)]
mod live_tests {
    use super::resolve_live_runner;
    use serde_json::json;

    fn state() -> serde_json::Value {
        json!({"runners": [
            {"name": "runner-old", "busy_at": 10.0, "job": {"job_id": 41}},
            {"name": "runner-new", "busy_at": 20.0, "job": {"job_id": 42}},
            {"name": "runner-idle", "busy_at": null, "job": {}}
        ]})
    }

    #[test]
    fn resolves_live_target_by_name_or_job_id() {
        let state = state();
        assert_eq!(
            resolve_live_runner(&state, Some("runner-old")).unwrap()["name"],
            "runner-old"
        );
        assert_eq!(
            resolve_live_runner(&state, Some("42")).unwrap()["name"],
            "runner-new"
        );
    }

    #[test]
    fn latest_prefers_most_recent_busy_runner() {
        let state = state();
        assert_eq!(
            resolve_live_runner(&state, None).unwrap()["name"],
            "runner-new"
        );
        assert_eq!(
            resolve_live_runner(&state, Some("latest")).unwrap()["name"],
            "runner-new"
        );
    }

    #[test]
    fn missing_live_target_is_actionable() {
        let error = resolve_live_runner(&state(), Some("missing"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("no live runner or job"));
    }

    #[test]
    fn latest_requires_a_busy_runner() {
        let state = json!({"runners": [{"name": "idle", "busy_at": null, "job": {}}]});
        assert!(resolve_live_runner(&state, None)
            .unwrap_err()
            .to_string()
            .contains("no busy live runners"));
    }
}
