#!/usr/bin/python3
"""A per-slot build cache for jobs: `homerunner-build-cache DIR...`.

Run from a step after checkout. Each DIR's `target/` becomes a link into the
slot's cache (HOMERUNNER_BUILD_CACHE), so cargo reuses the previous job's build.
A fresh checkout stamps every file with the current time, which would make cargo
rebuild every workspace crate anyway; so this also gives each tracked file whose
content matches the previous job's its mtime from then. Changed files keep the
checkout time, newer than anything in the cache, so cargo rebuilds exactly what a
laptop would after `git checkout`.

The runner's job-completed hook (`homerunner-build-cache --save`) records the
mtimes for the next job. A job that never saves (killed runner) leaves no record,
and the next job rebuilds the workspace: the record is deleted before anything
builds, so it can only describe the build the cache holds.
"""

import json
import os
import subprocess
import sys

CACHE = os.environ.get("HOMERUNNER_BUILD_CACHE", "")
RECORD = os.path.join(CACHE, "mtimes.json")
PENDING = os.path.join(CACHE, "pending-save")


def tracked(root):
    """{path: blob} for the regular files git tracks under root."""
    out = subprocess.run(
        ["git", "-C", root, "ls-files", "-s", "-z"],
        check=True,
        capture_output=True,
    ).stdout
    files = {}
    for entry in out.split(b"\0"):
        if not entry:
            continue
        meta, path = entry.split(b"\t", 1)
        mode, blob, _stage = meta.split(b" ")
        if mode in (b"100644", b"100755"):
            files[os.fsdecode(path)] = blob.decode()
    return files


def restore(dirs):
    root = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    try:
        with open(RECORD) as f:
            record = json.load(f)
    except (OSError, ValueError):
        record = {}
    if record.get("root") != root:
        record = {}
    # Delete before anything builds: from here the cache holds this job's build.
    if os.path.exists(RECORD):
        os.remove(RECORD)
    with open(PENDING, "w") as f:
        f.write(root)

    previous = record.get("files", {})
    kept = 0
    for path, blob in tracked(root).items():
        old = previous.get(path)
        if old and old[0] == blob:
            os.utime(os.path.join(root, path), ns=(old[1], old[1]), follow_symlinks=False)
            kept += 1
    print(f"homerunner-build-cache: {kept} unchanged files keep their mtimes")

    for d in dirs:
        target = os.path.join(os.path.abspath(d), "target")
        rel = os.path.relpath(os.path.abspath(d), root)
        cached = os.path.join(CACHE, "target", rel.replace("/", "_") if rel != "." else "_root")
        os.makedirs(cached, exist_ok=True)
        if os.path.islink(target) or not os.path.exists(target):
            if os.path.islink(target):
                os.remove(target)
            os.symlink(cached, target)
            print(f"homerunner-build-cache: {os.path.relpath(target, root)} -> {cached}")
        else:
            print(f"homerunner-build-cache: {target} already exists; not cached")


def save():
    try:
        with open(PENDING) as f:
            root = f.read().strip()
    except OSError:
        return
    os.remove(PENDING)
    # A tracked file the job changed is left out: the next job gives it a fresh mtime.
    changed = subprocess.run(
        ["git", "-C", root, "diff", "--name-only", "-z", "HEAD"],
        check=True,
        capture_output=True,
    ).stdout.split(b"\0")
    changed = {os.fsdecode(p) for p in changed if p}
    files = {}
    for path, blob in tracked(root).items():
        if path in changed:
            continue
        try:
            st = os.lstat(os.path.join(root, path))
        except OSError:
            continue
        files[path] = [blob, st.st_mtime_ns]
    tmp = RECORD + ".tmp"
    with open(tmp, "w") as f:
        json.dump({"root": root, "files": files}, f)
    os.replace(tmp, RECORD)


def main():
    if not CACHE or not os.path.isdir(CACHE):
        if sys.argv[1:2] != ["--save"]:
            print("homerunner-build-cache: no HOMERUNNER_BUILD_CACHE here; building from scratch")
        return 0
    if sys.argv[1:2] == ["--save"]:
        try:
            save()
        except Exception as e:  # a job-completed hook must never fail the job
            print(f"homerunner-build-cache: not saved ({e})")
        return 0
    try:
        restore(sys.argv[1:] or ["."])
    except Exception as e:
        # An unusable cache must not fail the job: build in-tree, and record nothing,
        # since the cache won't hold this job's build.
        print(f"homerunner-build-cache: cache unusable ({e}); building from scratch")
        try:
            os.remove(PENDING)
        except OSError:
            pass
        for d in sys.argv[1:] or ["."]:
            target = os.path.join(d, "target")
            if os.path.islink(target):
                os.remove(target)
    return 0


if __name__ == "__main__":
    sys.exit(main())
