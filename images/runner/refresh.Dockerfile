# Swaps GitHub's runner program inside an image homerunner already built, leaving
# its toolchains alone (src/image.rs).
ARG IMAGE
FROM ghcr.io/actions/actions-runner:latest AS latest
FROM ${IMAGE}
RUN --mount=type=bind,from=latest,source=/home/runner,target=/latest \
    set -eu; cd /home/runner; \
    rm -rf bin externals; cp -a /latest/[!.]* .; \
    runuser -u runner -- bin/Runner.Listener --version; \
    rm -rf _diag
