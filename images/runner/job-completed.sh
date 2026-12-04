#!/usr/bin/env bash
# The runner's job-completed hook: record the build cache's mtimes for the next job.
exec /usr/local/bin/homerunner-build-cache --save
