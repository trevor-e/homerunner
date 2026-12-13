#!/usr/bin/env bash
set -uo pipefail

# cgroup v2 nesting setup, same dance as the official docker:dind entrypoint:
# move root-cgroup processes into an init group and delegate controllers.
if [ -f /sys/fs/cgroup/cgroup.controllers ]; then
  mkdir -p /sys/fs/cgroup/init
  xargs -rn1 < /sys/fs/cgroup/cgroup.procs > /sys/fs/cgroup/init/cgroup.procs 2>/dev/null || true
  sed -e 's/ / +/g' -e 's/^/+/' < /sys/fs/cgroup/cgroup.controllers \
    > /sys/fs/cgroup/cgroup.subtree_control 2>/dev/null || true
fi

dockerd_args=(--host=unix:///var/run/docker.sock)
if [ -n "${REGISTRY_MIRROR:-}" ]; then
  dockerd_args+=(--registry-mirror="$REGISTRY_MIRROR")
fi
dockerd "${dockerd_args[@]}" >/var/log/dockerd.log 2>&1 &

for _ in $(seq 1 30); do
  docker info >/dev/null 2>&1 && break
  sleep 1
done
if ! docker info >/dev/null 2>&1; then
  # Degrade rather than die: jobs without services:/container: still run fine.
  echo "WARNING: inner dockerd failed to start; services: blocks will fail" >&2
  tail -n 20 /var/log/dockerd.log >&2 || true
else
  # On disk (HOMERUNNER_SLOT_DIR=/var/lib/docker) the slot volume may hold the
  # previous job's runtime objects. Keep images/build layers, but never carry
  # containers, networks, or volumes (services and job data) across jobs. On a
  # tmpfs there is nothing here and these return at once.
  docker ps -aq | xargs -r docker rm -f >/dev/null 2>&1 || true
  docker volume prune -f >/dev/null 2>&1 || true
  docker network prune -f >/dev/null 2>&1 || true
fi

# Volumes created by an older image may be root-owned; top-level chown is
# enough (contents written by runner stay runner-owned).
chown runner:runner /home/runner/.cache \
  /home/runner/.local /home/runner/.local/share /home/runner/.local/share/pnpm \
  /home/runner/.local/share/pnpm/store 2>/dev/null || true

# Cargo's shared download cache (Dockerfile): bind mounts, so paths stay canonical.
install -d -o runner -g runner /home/runner/.cache/cargo \
  /home/runner/.cache/cargo/registry /home/runner/.cache/cargo/git
mount --bind /home/runner/.cache/cargo/registry /home/runner/.cargo/registry
mount --bind /home/runner/.cache/cargo/git /home/runner/.cargo/git

# The slot's persistent volume, at HOMERUNNER_SLOT_DIR: /var/lib/homerunner-slot
# when the inner Docker's data is on a tmpfs (docker_tmpfs_gb), or /var/lib/docker
# itself when it is on disk (and in images run by an older homerunner).
slot_dir=${HOMERUNNER_SLOT_DIR:-/var/lib/docker}

# The slot's build cache: a directory in that volume, bind-mounted where jobs can
# write it, for `homerunner-build-cache`. Kept under HOMERUNNER_BUILD_CACHE_MAX_GB
# by evicting its least recently used build output (never by starting it over);
# the volume itself goes after docker_cache_max_age_days unused.
if [ -n "${HOMERUNNER_CACHE_SLOT:-}" ] && mountpoint -q "$slot_dir"; then
  build=$slot_dir/homerunner-build
  install -d -o runner -g runner "$build" /home/runner/.build-cache
  mount --bind "$build" /home/runner/.build-cache
  export HOMERUNNER_BUILD_CACHE=/home/runner/.build-cache
  export ACTIONS_RUNNER_HOOK_JOB_COMPLETED=/opt/homerunner/job-completed.sh
  # Trim in the background, so measuring a big cache never delays the runner's
  # registration. The lock is taken here, before the runner starts, and only the
  # trim keeps it (fd 9 is closed before exec), so a job's
  # `homerunner-build-cache` waits for the trim rather than racing it.
  exec 9>"$build/.lock"
  flock 9
  homerunner-build-cache --trim "${HOMERUNNER_BUILD_CACHE_MAX_GB:-25}" &
  exec 9>&-
  # A volume that was this slot's /var/lib/docker before the inner Docker moved
  # to a tmpfs still holds its old images and containers. They are never read
  # again; delete them once, in the background, keeping the build cache.
  if [ "$slot_dir" != /var/lib/docker ]; then
    old=()
    for entry in buildkit containerd containers engine-id image network overlay2 \
        plugins rootfs runtimes swarm tmp trust volumes; do
      [ -e "$slot_dir/$entry" ] && old+=("$slot_dir/$entry")
    done
    if [ ${#old[@]} -gt 0 ]; then
      nice -n 19 ionice -c 3 rm -rf "${old[@]}" &
    fi
  fi
fi

if [ -z "${HOMERUNNER_JIT_CONFIG:-}" ]; then
  echo "HOMERUNNER_JIT_CONFIG not set" >&2
  exit 64
fi

# GPU (`gpu = true`): join the groups that own the host's render nodes, by GID,
# since the host's group numbers needn't match the image's.
if [ -n "${HOMERUNNER_GPU:-}" ]; then
  for node in /dev/dri/renderD* /dev/dri/card*; do
    [ -e "$node" ] || continue
    gid=$(stat -c %g "$node")
    [ "$gid" -eq 0 ] && continue
    group=$(getent group "$gid" | cut -d: -f1)
    [ -n "$group" ] || { group=hostgpu$gid; groupadd -g "$gid" "$group"; }
    usermod -aG "$group" runner
  done
fi

exec runuser -u runner -- /home/runner/run.sh --jitconfig "$HOMERUNNER_JIT_CONFIG"
