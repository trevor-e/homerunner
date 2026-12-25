# homerunner swaps in newer runners daily without rebuilding this (refresh.Dockerfile).
FROM ghcr.io/actions/actions-runner:latest

USER root
ENV DEBIAN_FRONTEND=noninteractive
ENV AGENT_TOOLSDIRECTORY=/opt/hostedtoolcache

RUN apt-get update && apt-get install -y --no-install-recommends \
      git git-lfs gh openssh-client curl wget jq rsync file patch \
      tar gzip bzip2 zstd zip unzip xz-utils ca-certificates gnupg locales \
      build-essential cmake ninja-build pkg-config libssl-dev libffi-dev \
      sudo iptables util-linux python3 python3-venv python3-pip \
    && echo "runner ALL=(ALL) NOPASSWD:ALL" > /etc/sudoers.d/runner \
    && chmod 0440 /etc/sudoers.d/runner \
    && rm -rf /var/lib/apt/lists/*

# Keep setup-python fast without a shared writable tool cache. Resolve the
# publisher's current artifact for each configured version (space-separated) and
# verify it using the checksums from the same release. Each also gets a
# `python3.X` link on PATH, where uv looks before downloading its own.
ARG PYTHON_VERSIONS=3.13.1
RUN set -eux; \
    case "$(dpkg --print-architecture)" in \
      arm64) python_arch=arm64 ;; \
      amd64) python_arch=x64 ;; \
      *) \
        echo "unsupported Python tool-cache architecture: $(dpkg --print-architecture)" >&2; \
        exit 1 \
        ;; \
    esac; \
    curl -fsSL --retry 3 \
      https://raw.githubusercontent.com/actions/python-versions/main/versions-manifest.json \
      -o /tmp/python-versions.json; \
    for PYTHON_VERSION in ${PYTHON_VERSIONS}; do \
      download_url="$(jq -r \
        --arg version "${PYTHON_VERSION}" \
        --arg arch "${python_arch}" \
        '.[] | select(.version == $version) | .files[] | select(.platform == "linux" and .platform_version == "24.04" and .arch == $arch) | .download_url' \
        /tmp/python-versions.json)"; \
      test -n "${download_url}"; \
      test "${download_url}" != null; \
      archive="${download_url##*/}"; \
      checksum_url="${download_url%/*}/hashes.sha256"; \
      curl -fL --retry 3 "${download_url}" -o "/tmp/${archive}"; \
      curl -fsSL --retry 3 "${checksum_url}" -o /tmp/python-hashes.sha256; \
      python_sha256="$(awk -v archive="${archive}" '$2 == archive { print $1 }' /tmp/python-hashes.sha256)"; \
      test -n "${python_sha256}"; \
      echo "${python_sha256}  /tmp/${archive}" | sha256sum --check; \
      mkdir /tmp/python-toolcache; \
      tar -xzf "/tmp/${archive}" -C /tmp/python-toolcache; \
      (cd /tmp/python-toolcache && bash ./setup.sh); \
      test -f "${AGENT_TOOLSDIRECTORY}/Python/${PYTHON_VERSION}/${python_arch}.complete"; \
      minor="${PYTHON_VERSION%.*}"; \
      ln -sf "${AGENT_TOOLSDIRECTORY}/Python/${PYTHON_VERSION}/${python_arch}/bin/python${minor}" \
        "/usr/local/bin/python${minor}"; \
      "python${minor}" --version; \
      rm -rf "/tmp/${archive}" /tmp/python-toolcache /tmp/python-hashes.sha256; \
    done; \
    chown -R runner:runner "${AGENT_TOOLSDIRECTORY}"; \
    rm -f /tmp/python-versions.json

# setup-node uses the same tool-cache convention. Node publishes architecture-
# specific archives and release checksum lists at stable URLs.
ARG NODE_VERSION=24.14.0
RUN set -eux; \
    case "$(dpkg --print-architecture)" in \
      arm64) node_arch=arm64 ;; \
      amd64) node_arch=x64 ;; \
      *) \
        echo "unsupported Node tool-cache architecture: $(dpkg --print-architecture)" >&2; \
        exit 1 \
        ;; \
    esac; \
    archive="node-v${NODE_VERSION}-linux-${node_arch}.tar.xz"; \
    release_url="https://nodejs.org/dist/v${NODE_VERSION}"; \
    curl -fL --retry 3 "${release_url}/${archive}" -o "/tmp/${archive}"; \
    curl -fsSL --retry 3 "${release_url}/SHASUMS256.txt" -o /tmp/node-hashes.sha256; \
    node_sha256="$(awk -v archive="${archive}" '$2 == archive { print $1 }' /tmp/node-hashes.sha256)"; \
    test -n "${node_sha256}"; \
    echo "${node_sha256}  /tmp/${archive}" | sha256sum --check; \
    node_toolcache="${AGENT_TOOLSDIRECTORY}/node/${NODE_VERSION}/${node_arch}"; \
    mkdir -p "${node_toolcache}"; \
    tar -xJf "/tmp/${archive}" --strip-components=1 -C "${node_toolcache}"; \
    touch "${AGENT_TOOLSDIRECTORY}/node/${NODE_VERSION}/${node_arch}.complete"; \
    "${node_toolcache}/bin/node" --version; \
    chown -R runner:runner "${AGENT_TOOLSDIRECTORY}"; \
    rm -f "/tmp/${archive}" /tmp/node-hashes.sha256

# Docker engine: each runner container runs a private dockerd (started by the
# entrypoint) so `services:` blocks get GitHub-hosted localhost semantics and
# concurrent jobs can't collide on published ports.
RUN install -m 0755 -d /etc/apt/keyrings \
    && curl -fsSL https://download.docker.com/linux/ubuntu/gpg -o /etc/apt/keyrings/docker.asc \
    && echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/ubuntu noble stable" \
       > /etc/apt/sources.list.d/docker.list \
    && apt-get update && apt-get install -y --no-install-recommends \
      docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin \
    && usermod -aG docker runner \
    && rm -rf /var/lib/apt/lists/*

# ubuntu-latest parity for CI scripts: `nc` (port checks) and the PostgreSQL client
# (psql, pg_dump). From PGDG because noble's client is 16, and pg_dump refuses a
# newer server; the newest client handles every older one.
RUN curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc -o /etc/apt/keyrings/postgresql.asc \
    && echo "deb [signed-by=/etc/apt/keyrings/postgresql.asc] https://apt.postgresql.org/pub/repos/apt noble-pgdg main" \
       > /etc/apt/sources.list.d/pgdg.list \
    && apt-get update && apt-get install -y --no-install-recommends \
      netcat-openbsd postgresql-client \
    && rm -rf /var/lib/apt/lists/*

# Playwright chromium system deps baked in so `playwright install --with-deps`
# has nothing left to apt-install (sudo covers stragglers).
RUN apt-get update && apt-get install -y --no-install-recommends \
      libasound2t64 libatk-bridge2.0-0 libatk1.0-0 libatspi2.0-0 libcairo2 \
      libcups2 libdbus-1-3 libdrm2 libgbm1 libnspr4 libnss3 libpango-1.0-0 \
      libwayland-client0 libx11-6 libxcb1 libxcomposite1 libxdamage1 libxext6 \
      libxfixes3 libxkbcommon0 libxrandr2 fonts-liberation fonts-unifont \
    && rm -rf /var/lib/apt/lists/*

# Cache-volume mountpoints must pre-exist owned by runner: Docker creates
# missing mountpoint parents as root, which breaks uv/pnpm writing to
# ~/.local and ~/.cache. The baked tool cache lives in the image's private
# writable layer rather than a shared volume, so setup-* installs cannot race.
RUN mkdir -p /home/runner/.cache /home/runner/.local/share/pnpm/store \
    && chown -R runner:runner /home/runner/.cache /home/runner/.local

# Rust, as on ubuntu-latest: rustup on PATH with a default toolchain, so jobs
# skip a per-job rustup download. RUST_TOOLCHAINS is space-separated and the
# first is the default; a repo whose rust-toolchain.toml pins one of them uses it
# as-is, and rustup still installs any other on first use. Like the tool cache,
# it lives in the image, not a shared volume, so concurrent jobs cannot race.
ARG RUST_TOOLCHAINS=stable
ENV RUSTUP_HOME=/home/runner/.rustup \
    CARGO_HOME=/home/runner/.cargo \
    PATH=/home/runner/.cargo/bin:$PATH
USER runner
RUN set -eux; \
    set -- ${RUST_TOOLCHAINS}; \
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 https://sh.rustup.rs \
      | sh -s -- -y --no-modify-path --profile minimal --default-toolchain "$1" \
          --component clippy --component rustfmt; \
    for toolchain in "$@"; do \
      rustup toolchain install "$toolchain" --profile minimal \
        --component clippy --component rustfmt; \
    done; \
    rustup show

# Cargo tools CI installs, prebuilt: CARGO_TOOLS is `;`-separated
# `cargo install --locked` arguments. Cargo records each install, so a job
# running the same `cargo install` finds it already installed and moves on.
# The second pass, after dropping the build's registry, is a no-op that keeps
# just these crates' index entries, so that check needs no network (~5s each).
ARG CARGO_TOOLS=
RUN set -eux; \
    install_tools() { \
      printf '%s\n' "${CARGO_TOOLS}" | tr ';' '\n' | while read -r tool; do \
        [ -n "$tool" ] || continue; \
        CARGO_TARGET_DIR=/tmp/cargo-tools cargo install --locked $tool; \
      done; \
    }; \
    install_tools; \
    rm -rf /tmp/cargo-tools "${CARGO_HOME}/registry" "${CARGO_HOME}/git"; \
    install_tools
USER root

# libheif's HEVC decoder (adulting, rust-foundation) builds only when libde265 is
# there; their CI apt-installs it otherwise, an apt-get update per job that took
# 19-204s on this network. Last, so adding it leaves the Rust layers cached.
RUN apt-get update && apt-get install -y --no-install-recommends libde265-dev \
    && rm -rf /var/lib/apt/lists/*

# llmd: hb-subset's build script runs bindgen (libclang); its C ABI test runs under valgrind;
# its wasm tests compare pixels through ImageMagick and poppler. mold is a faster linker any
# Rust repo can opt into. Baked so those jobs skip an apt-get update each (19-204s here).
RUN apt-get update && apt-get install -y --no-install-recommends \
      libclang-dev valgrind imagemagick poppler-utils mold \
    && rm -rf /var/lib/apt/lists/*

# The wasm32 standard library for every baked toolchain (llmd's wasm binding), so a
# rust-toolchain.toml that lists the target doesn't download it per job.
USER runner
RUN set -eux; set -- ${RUST_TOOLCHAINS}; \
    for toolchain in "$@"; do rustup target add --toolchain "$toolchain" wasm32-unknown-unknown; done
USER root

# Mesa's GL and Vulkan drivers, for repos with `gpu = true`: homerunner passes the
# host's /dev/dri and the entrypoint gives `runner` its groups, so Chromium's ANGLE
# renders WebGL on the GPU instead of SwiftShader (tactics' smoke suite: 2-3x faster).
RUN apt-get update && apt-get install -y --no-install-recommends \
      libegl1 libegl-mesa0 libgl1-mesa-dri libgbm1 mesa-vulkan-drivers libvulkan1 \
    && rm -rf /var/lib/apt/lists/*

# Cargo's downloads (registry, git checkouts) are shared by every runner through
# ~/.cache/cargo, a shared volume, so its baked bin/ stays the image's. The
# entrypoint bind-mounts the directories (a symlink would change the paths
# proc macros like askama resolve templates against); cargo's lock files and
# cache tracker are links, so its cross-process locking spans containers and its
# automatic gc (unused downloads go after 1-3 months) bounds the shared copy.
# cargo-audit keeps the RustSec database there as well (it locks
# advisory-db.lock beside it).
RUN for entry in .package-cache .package-cache-mutate .global-cache; do \
      rm -f "/home/runner/.cargo/$entry"; \
      ln -s "/home/runner/.cache/cargo/$entry" "/home/runner/.cargo/$entry"; \
      chown -h runner:runner "/home/runner/.cargo/$entry"; \
    done; \
    rm -rf /home/runner/.cargo/registry /home/runner/.cargo/git \
      /home/runner/.cargo/advisory-db /home/runner/.cargo/advisory-db.lock; \
    install -d -o runner -g runner /home/runner/.cargo/registry /home/runner/.cargo/git; \
    printf '[database]\npath = "/home/runner/.cache/cargo/advisory-db"\nfetch = true\nstale = false\n' > /home/runner/.cargo/audit.toml; \
    chown runner:runner /home/runner/.cargo/audit.toml

# mbx (Mr Boxington, jdx/mr-boxington), a Rust build cache. Its cargo shim is first
# on PATH, so a job's plain `cargo` runs through it with no workflow change. Its
# store, ~/.cache/mbx, is in the shared ~/.cache volume, so every runner of every
# repo reuses compilations; containers sharing a store each need their own
# compiler shim directory (MBX_SHIMS_DIR, in the image). Managed targets are off:
# a repo's checkout path is the same in every slot, so two of its jobs would share
# one managed target, so target/ stays where the job or homerunner-build-cache puts
# it. MBX_GC_MAX_TOTAL_SIZE bounds the shared store. Bypass: ~/.cargo/bin/cargo.
ARG MBX_VERSION=2.4.0
ARG MBX_SHA256_X86_64=82b84e9aff361d21a7285358d9bc311b8967705e335102de8b003b6d68fdef72
ARG MBX_SHA256_AARCH64=401330424f59896e3cd7befb63e10c01dda131eac70c9aea172be446da05a5a3
RUN set -eux; \
    arch=$(uname -m); \
    case "$arch" in \
      x86_64) sha=${MBX_SHA256_X86_64} ;; \
      aarch64) sha=${MBX_SHA256_AARCH64} ;; \
      *) echo "no mbx build for $arch" >&2; exit 1 ;; \
    esac; \
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o /tmp/mbx.tar.gz \
      "https://github.com/jdx/mr-boxington/releases/download/v${MBX_VERSION}/mbx-${arch}-unknown-linux-gnu.tar.gz"; \
    echo "${sha}  /tmp/mbx.tar.gz" | sha256sum -c -; \
    tar xzf /tmp/mbx.tar.gz -C /usr/local/bin mbx; \
    rm /tmp/mbx.tar.gz; \
    mbx --version
ENV PATH=/home/runner/.local/share/mbx/bin:$PATH \
    MBX_SHIMS_DIR=/home/runner/.local/share/mbx/shims \
    MBX_TARGET_VIEWS=0 \
    MBX_GC_MAX_TOTAL_SIZE=40GiB
USER runner
RUN mbx setup && rm -rf /home/runner/.cache/mbx && ls -la /home/runner/.local/share/mbx/bin/cargo
USER root

# The inner dockerd cannot nest overlayfs on the container's own overlay FS.
VOLUME /var/lib/docker

# `homerunner-build-cache DIR...`: target/ in the slot's build cache (README).
COPY build-cache.py /usr/local/bin/homerunner-build-cache
COPY job-completed.sh /opt/homerunner/job-completed.sh
COPY entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh /usr/local/bin/homerunner-build-cache /opt/homerunner/job-completed.sh
ENTRYPOINT ["/entrypoint.sh"]
