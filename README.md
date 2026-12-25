# homerunner

**Use your beefy dev computers to run fast, agent-friendly GitHub Actions
without burning hosted-runner minutes.**

Homerunner runs ephemeral self-hosted runners for your private repos, spawned
per job and kept warm only for a while after each one, so an idle machine runs
no containers at all. Jobs and checks still behave like normal GitHub Actions,
but they run on hardware you already own, with local caches, searchable logs,
and debuggable workspaces. Your personal projects keep running even after your GitHub-hosted
runner quota is gone.

Avoiding quota is the immediate win. The second is a much tighter optimization
loop: see which jobs are slow or flaky, inspect them locally, fix the bottleneck,
and measure the next run. We used that loop to get a real CI suite down to about
a minute.

## Why homerunner

- **Keep CI running.** Jobs use your machines instead of consuming
  GitHub-hosted runner minutes—especially useful for personal projects.
- **Fast feedback.** Runners stay warm after a job so follow-up pushes skip
  the cold start, queued jobs burst across available capacity, and isolated
  Docker layer caches speed up repeat builds.
- **Cheap to leave on.** Nothing runs between pushes, and the supervisor is a
  small background-priority process, so it can share a machine that is really
  for something else.
- **Optimization you can see.** The dashboard tracks duration, pass rate,
  memory, OOMs, and regressions across runs. Global search makes retained logs
  easy to explore.
- **Debug the real failure.** Every job keeps its step logs. Failed jobs can
  keep their entire workspace, so `homerunner exec` reopens the exact checkout,
  build state, and temp files that failed.
- **Built for agents.** CLI commands support JSON, `homerunner mcp` exposes the
  same data as tools, and [`skills/homerunner`](skills/homerunner/SKILL.md)
  packages the debugging workflow for coding agents.
- **Fresh job isolation.** Each runner handles one job in its own container or
  VM, gets replaced afterward, and has a private dockerd so `services:` works
  like it does on GitHub-hosted runners.

> [!WARNING]
> Private repos only. On a public repo, fork PRs run arbitrary code on your
> machine.
>
> The `docker` runtime is **not a security boundary**: runners are
> `--privileged` (the inner dockerd requires it), and a privileged container
> can escape to the host by design. Treat every job as if it runs directly on
> your machine, and only point homerunner at code you'd run there yourself.
> The per-job VMs of `apple-container` are the stronger story, but shared
> caches and your local network are still exposed to whatever a job does.

## Setup

Download the archive for your platform from the
[latest GitHub release](https://github.com/trevor-e/homerunner/releases/latest),
extract it, and put `homerunner` (or `homerunner.exe`) somewhere on your
`PATH`. Release assets are available for Apple Silicon Macs, Intel Macs, and
64-bit Windows, with a SHA-256 checksum beside each archive.

On macOS, `/usr/local/bin` gives the launchd agent a stable executable path:

```sh
sudo install homerunner /usr/local/bin/homerunner
```

Then configure the runtime:

```sh
brew install gh && gh auth login      # token: repo scope
homerunner init --repo you/yourrepo   # writes config, builds the runner image, checks access
homerunner install                    # launchd agent (or `run` for foreground)
```

Windows support is currently experimental and requires Docker Desktop using
Linux containers. Run `homerunner run` in the foreground or arrange it with
your preferred service manager; `homerunner install` is launchd-only. To build
from source instead, install Rust and run `cargo install --path .`.

The Dockerfile is embedded in the binary, so `init` on a fresh machine needs
nothing but Docker (or apple/container) and `gh`. On a Mac, prefer
[OrbStack](https://orbstack.dev) to Docker Desktop for the `docker` runtime:
Docker Desktop's idle overhead is paid whether or not any container is
running, which defeats an always-on supervisor whose whole point is to cost
nothing between pushes. (OrbStack is free for personal use, licensed for commercial use.)
`init` picks defaults by arch — `apple-container`/arm64 labels on Apple
Silicon, `docker`/x64 otherwise — and leaves an existing config alone.

The runner image includes configurable Python and Node versions in the Actions
tool cache, so `actions/setup-python` and `actions/setup-node` can select them
without downloading a toolchain for every ephemeral job. Other versions remain
installable in the job's private container layer. The defaults are Python
3.13.1 and Node 24.14.0; change them in the config and run `homerunner
build-image` to rebuild:

```toml
[toolchains]
python = "3.13.1"   # or a list: ["3.13.1", "3.14.10"]
node = "24.14.0"
```

Each Python version is also linked as `python3.X` on `PATH`, where uv finds it
before downloading its own.

Rust is baked in as on `ubuntu-latest`: rustup on `PATH` with the `stable`
toolchain by default. `rust` lists toolchains to preinstall (the first is the
default), so a repo whose `rust-toolchain.toml` pins one skips the download;
rustup still installs any other on first use. `cargo_tools` lists `cargo
install --locked` arguments, one tool each, built into the image; cargo
records them, so a job running the same `cargo install` finds the tool
already installed:

```toml
[toolchains]
rust = ["1.97.1", "1.97.0"]
cargo_tools = [
  "cargo-nextest --version 0.9.151",
  "sqlx-cli --version 0.9.0 --no-default-features --features postgres,rustls",
]
```

The image also includes common `ubuntu-latest` utilities and native build
prerequisites such as GitHub CLI, Git LFS, SSH, rsync, CMake, Ninja,
`pkg-config`, OpenSSL headers, and compression tools.

Then set `runs-on: [self-hosted, linux, x64]` in your workflows.

## Commands

| | |
|---|---|
| `run` | supervisor + dashboard (http://127.0.0.1:4123) in the foreground |
| `status` | pool summary |
| `jobs [--json]` | job history, with log/workspace availability |
| `analytics [--repo …] [--workflow …] [--job-name …] [--since 30d] [--json]` | cross-run pass-rate, duration, CPU/memory, OOM, and regression analysis |
| `repair-durations [--since 30d] [--dry-run]` | correct job end times recorded late by older versions from GitHub's (one REST call per workflow run) |
| `why [job] [--json]` | failure digest: what ran, log excerpt around the error |
| `logs [job]` | full captured step logs (`latest`, `latest-failed`, or an id) |
| `search <query> [--since 30d] [--json]` | search retained logs across jobs with repo/workflow/branch/step/severity filters |
| `steps [job] [--json]` | detected step line ranges and error/warning counts |
| `exec [job] [-- cmd]` | shell inside a kept failed-job workspace; `-- cmd` runs one command, no TTY (for agents/scripts) |
| `live [runner-or-job] [-- cmd]` | attach to a live runner (default: latest busy runner), or run one command without a TTY |
| `gc [--dry-run] [--json]` | reconcile retained artifacts and enforce cleanup policy |
| `lease [project] [--share 3] [--for 2h] [--note …] [--end]` | give a project a bigger share of the CPU for a while; alone, list the leases |
| `events [--json]` | follow the live event stream (`job_started`, `job_result`, `burst`, …; NDJSON with `--json`) |
| `mcp` | MCP server over stdio: `claude mcp add homerunner -- homerunner mcp` |
| `doctor` | check token, runtime, image, repo access |
| `init` / `install` / `build-image` | one-time setup, launchd agent, image rebuild |

## Operations

- The dashboard at [http://127.0.0.1:4123](http://127.0.0.1:4123) shows live
  capacity, runners, job history, analytics, retained logs, and global search.
- Failed Docker jobs can keep their workspace as a local image
  (`keep_failed_workspaces`, default 0, so off). `homerunner exec` opens it and
  `homerunner gc --dry-run` previews cleanup. A workspace is often several GB,
  so it is not kept while the disk is busy (more than 10% of the last 10 s with
  every task stalled on I/O): committing it then takes ten minutes or more.
- Optional `[[monitors]]` rules flag slow, repeatedly failing, OOM-killed, or
  regex-matching jobs. Rules can retain the matched workspace; see
  `config.example.toml`.
- `cpus` and `memory_gb` (in `[defaults]` or per repo) cap each runner
  container with Docker's `--cpus` and `--memory`; the job's service
  containers run inside it and share the cap. `min_available_memory_gb` in
  `[supervisor]` holds new runners while the host's MemAvailable, less what the
  runners just started will still use (their repo's average job peak), is below
  it, so a burst of heavy jobs queues instead of swapping. All are off by default.
- Repos with jobs running split the CPU evenly, however many runners each has
  (Docker's `--cpu-shares`, updated as jobs come and go). `homerunner lease
  <project>` counts one as 3 (`--share` up to 10) for 2 hours (`--for` up to
  12h), after which it ends by itself. A share only matters while the CPU is
  contended: a project that isn't using its lease costs the others nothing.
  With `lease_slice = "heavy-{project}.slice"` in `[supervisor]`, a lease also
  sets the weight of that systemd user slice, for local builds run in it
  (`systemd-run --user --scope --slice=heavy-myrepo.slice …`; characters other
  than letters and digits in the project's name become `_`).
- Containers are removed one at a time: several removals at once, as when a
  burst of jobs ends together, flood a slow disk's writeback and stall
  dockerd for everyone. Each `docker rm` attempt gives up after 3 minutes and
  is retried twice; a container that still won't go is removed at the next
  start. While a container create or removal has been running for
  `dockerd_stall_s` (default 120), retries included,
  dockerd is taken to be stalled on the disk and new runners wait: their
  creates would only queue behind it, and their jobs' writes would add to the
  load. The service log says when the hold starts and ends (`[dockerd]`).
- `gpu = true` (Docker on Linux) passes the host's `/dev/dri` into the runner
  and adds `runner` to the groups that own its render nodes. The image carries
  Mesa's GL and Vulkan drivers, so Chromium can render WebGL on the GPU with
  `--use-angle=vulkan` (or `gl-egl`) instead of SwiftShader. Off by default.
- The inner Docker that runs a job's service containers keeps its data
  (`/var/lib/docker`: images, containers) on a tmpfs of at most
  `docker_tmpfs_gb` (default 4). On disk, creating or removing a service
  container waits on a filesystem sync, which takes minutes while builds keep
  the disk busy; in memory it takes seconds. Images come from
  `registry_mirror` on each job (Postgres and Redis take about 0.55 GiB). The
  pages count against the runner's `memory_gb`, and the host's MemAvailable
  leaves them out (they can't be reclaimed), so `min_available_memory_gb` sees
  them. `docker_tmpfs_gb = 0` puts the data back on disk.
- `docker_layer_cache = true` gives each repo concurrency slot a persistent
  volume, at `/var/lib/homerunner-slot`, for its build cache (below). With
  `docker_tmpfs_gb = 0` the volume is the inner Docker's `/var/lib/docker`
  instead and also keeps pulled images and build layers; containers and
  networks are still cleared between jobs. Only enable it where jobs are
  allowed to reuse one another's build output.
- Cargo's downloads (registry, git dependencies, the RustSec database for
  `cargo audit`) live in `~/.cache/cargo` on the shared cache volume,
  bind-mounted into `CARGO_HOME`. Cargo's own file locks span the containers, and its
  automatic gc drops downloads unused for one to three months.
- With `docker_layer_cache`, each slot also has a build cache in its volume,
  `$HOMERUNNER_BUILD_CACHE`. After checkout, `homerunner-build-cache DIR...`
  links each `DIR/target` into it and gives every tracked file whose content
  is unchanged since the slot's previous job that job's mtime, so cargo
  rebuilds only what changed, as after a `git checkout` on a laptop. Tracked
  directories whose git tree is unchanged keep their mtimes too, so a build
  script with `rerun-if-changed=<dir>` doesn't rerun every job. A
  job-completed hook records the mtimes; a job that dies first leaves none,
  and the next one rebuilds the workspace. Past `build_cache_max_gb`
  (default 25) a runner's start trims the cache in the background, evicting
  the least recently used incremental state and then build units down to 80%
  of the limit, so it never goes cold; the job's `homerunner-build-cache`
  waits for a trim in progress. It measures at most every 6 hours per slot.
  The cache goes with the volume after `docker_cache_max_age_days` unused. Off homerunner the command is
  missing, so guard it:

  ```yaml
  - run: if command -v homerunner-build-cache >/dev/null; then homerunner-build-cache backend; fi
  ```

- Rust compilations go through [mbx](https://github.com/jdx/mr-boxington)
  (Mr Boxington), pinned in the image with its cargo shim first on `PATH`, so
  plain `cargo` needs no workflow change. Its store, `~/.cache/mbx`, is on the
  shared cache volume, so a crate one repo's job compiled is restored in any
  other slot or repo with the same inputs. That covers work a slot's build cache
  doesn't hold, such as a slot's first job or dependencies another repo shares.
  Managed targets are off (`MBX_TARGET_VIEWS=0`), so `target/` stays where the
  job or `homerunner-build-cache` puts it. `MBX_GC_MAX_TOTAL_SIZE` (40 GiB)
  bounds the store. `~/.cargo/bin/cargo` bypasses mbx.

Cleanup runs at startup, after completed jobs, and daily. Log, workspace,
metadata, event, cache, and service-log retention are all bounded in config.

## Notes

- **Idle cost is zero by default.** A queued job is picked up by the
  supervisor's poll (every `poll_interval_s`, default 5s) and gets a fresh
  runner. The repo is also polled 2 seconds after each of its jobs starts,
  and 2 and 6 seconds after it ends, so the jobs queued with it and the
  jobs that `needs:` it don't wait for the next poll. The poll sends the
  last answer's ETag, and GitHub doesn't count an unchanged answer (a 304)
  against the hourly request limit, so idle repos cost none of it. If
  GitHub refuses a request over its limits, polling stops until the time it
  gives. Once a job has run, `warm` listeners (default 1) stay up for
  `warm_for_min` (default 30) so the follow-up pushes get push-latency
  pickups, then decay and the repo is back to no containers. `reserved`
  listeners (default 0) stay up 24/7 instead, for repos where the
  on-demand latency matters more than an idle runner's RAM. Queued jobs
  burst the pool up to `max` either way; if `max == reserved` everywhere,
  nothing ever polls. When `max_total_runners` is what stops a burst, the
  poll stops idle listeners of repos with nothing queued (never below their
  `reserved`) to make room. A runner stops counting against any cap the
  moment its job ends: the container's shutdown, copying its logs,
  snapshotting a failed workspace, removing the container and cleanup all
  happen off the slot (`homerunner status` lists them as draining). Its
  cache lane is reused once the container has exited.
- The supervisor itself is a small Rust process that mostly sleeps, and
  `install` registers it as a launchd *Background* process so it yields
  CPU/IO to whatever else the machine does. What a job costs is up to the
  job; `caffeinate` only holds the Mac awake while one is running.
- Add a `concurrency` block with `cancel-in-progress` to your workflows, or
  superseded pushes hold runners.
- GitHub rejects runners that are a few versions stale, so the supervisor
  checks daily for a new `actions/runner` and swaps it into the image, leaving
  the toolchains alone. The image from before is kept as
  `homerunner-runner:previous`; to go back, tag it `homerunner-runner:local`.
  This covers the default image on Docker. On apple/container, or with your own
  `image`, rebuild when releases move on.
- Jobs queue while the Mac sleeps; `caffeinate = true` keeps it awake mid-job.

## Development

Run the automated suite and strict lint checks with:

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

## Related: local-ci

[local-ci](https://github.com/redwoodjs/local-ci) runs workflows against your
dirty working tree before you push. Homerunner runs the real post-push GitHub
checks on your hardware. They compose well: local-ci is the preflight;
homerunner is the fast gatekeeper.
