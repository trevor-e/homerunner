---
id: q-dc82
title: "Each cache in a runner is its own mount (pnpm store volume, slot volume at HOMERUNNER_SLOT_DIR, tmpfs /var/lib/docker), so hardlinks and renames between them fail with EXDEV and fall back to copies, even though the volumes share the host's disk. A binary from t-8656 on, run with a runner image from before it, puts the build cache on the tmpfs; build the image before deploying the binary."
paths: [images/runner/**, src/runtime.rs]
severity: gotcha
status: active
source: t-8656
fixed_by: null
---
Each cache in a runner is its own mount (pnpm store volume, slot volume at HOMERUNNER_SLOT_DIR, tmpfs /var/lib/docker), so hardlinks and renames between them fail with EXDEV and fall back to copies, even though the volumes share the host's disk. A binary from t-8656 on, run with a runner image from before it, puts the build cache on the tmpfs: build the image before deploying the binary.
