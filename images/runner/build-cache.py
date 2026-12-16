#!/usr/bin/python3
"""A per-slot build cache for jobs: `homerunner-build-cache DIR...`.

Run from a step after checkout. Each DIR's `target/` becomes a link into the
slot's cache (HOMERUNNER_BUILD_CACHE), so cargo reuses the previous job's build.
A fresh checkout stamps every file with the current time, which would make cargo
rebuild every workspace crate anyway; so this also gives each tracked file whose
content matches the previous job's its mtime from then. Changed files keep the
checkout time, newer than anything in the cache, so cargo rebuilds exactly what a
laptop would after `git checkout`. Directories get the same treatment: a build
script's `rerun-if-changed=<dir>` makes cargo compare the newest mtime under the
directory, the directories themselves included, so each tracked directory whose
git tree is unchanged gets its mtime from then too.

The runner's job-completed hook (`homerunner-build-cache --save`) records the
mtimes for the next job. A job that never saves (killed runner) leaves no record,
and the next job rebuilds the workspace: the record is deleted before anything
builds, so it can only describe the build the cache holds.

`homerunner-build-cache --trim MAX_GB`, which the entrypoint starts in the
background, keeps the cache under MAX_GB without throwing it away: it evicts
least recently used incremental state first, then least recently used build
units, down to TRIM_TO of the limit. It runs at most every TRIM_EVERY_S per
cache, since measuring a big cache under load can take minutes. The entrypoint
takes the cache's lock (LOCK) before the runner starts and hands it to the
trim, and every other mode takes the lock too, so nothing builds in the cache
while units are being removed.
"""

import fcntl
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import time

CACHE = os.environ.get("HOMERUNNER_BUILD_CACHE", "")
RECORD = os.path.join(CACHE, "mtimes.json")
PENDING = os.path.join(CACHE, "pending-save")
LOCK = os.path.join(CACHE, ".lock")
TRIM_STATE = os.path.join(CACHE, "trim-state.json")
TRIM_EVERY_S = 6 * 3600
TRIM_TO = 0.8
# Cargo's classic layout names a unit's outputs `<name>-<16 hex digit hash>[.<ext>]`,
# the same hash across .fingerprint/, deps/, build/ and examples/. Its newer
# build-dir layout keeps each unit in build/<name>/<hash>/{fingerprint,out}.
UNIT_HASH = re.compile(r"-([0-9a-f]{16})(?:\.[^/]*)?$")
HASH_DIR = re.compile(r"^[0-9a-f]{16}$")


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


def tracked_dirs(root):
    """{path: tree} for the directories git tracks under root, the root itself as "."."""
    out = subprocess.run(
        ["git", "-C", root, "ls-tree", "-r", "-d", "-z", "HEAD"],
        check=True,
        capture_output=True,
    ).stdout
    tree = subprocess.run(
        ["git", "-C", root, "rev-parse", "HEAD^{tree}"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    dirs = {".": tree}
    for entry in out.split(b"\0"):
        if not entry:
            continue
        meta, path = entry.split(b"\t", 1)
        _mode, kind, oid = meta.split(b" ")
        if kind == b"tree":
            dirs[os.fsdecode(path)] = oid.decode()
    return dirs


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

    # Last: linking target/ above changed its parent's mtime.
    previous_dirs = record.get("dirs", {})
    kept_dirs = 0
    for path, tree in tracked_dirs(root).items():
        old = previous_dirs.get(path)
        if old and old[0] == tree:
            try:
                os.utime(os.path.join(root, path), ns=(old[1], old[1]), follow_symlinks=False)
            except OSError:
                continue
            kept_dirs += 1
    print(f"homerunner-build-cache: {kept_dirs} unchanged directories keep their mtimes")


def lock_cache():
    """Wait for the cache's lock (held by a trim in progress); None if there is none."""
    try:
        f = open(LOCK)
    except OSError:
        return None
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print("homerunner-build-cache: waiting for the cache trim to finish")
        start = time.monotonic()
        fcntl.flock(f, fcntl.LOCK_EX)
        print(f"homerunner-build-cache: waited {time.monotonic() - start:.0f}s")
    return f


def usage(path, seen, skip=frozenset()):
    """(bytes on disk, last use) under path, leaving out `skip`; hard links count once.

    Last use is the newest file atime or mtime. A directory's atime doesn't count:
    walking the cache (this function) reads every directory, but never a file.
    """
    total, newest = 0, 0.0
    stack = [path]
    while stack:
        p = stack.pop()
        if p in skip:
            continue
        try:
            st = os.lstat(p)
        except OSError:
            continue
        is_dir = stat.S_ISDIR(st.st_mode)
        newest = max(newest, st.st_mtime if is_dir else max(st.st_atime, st.st_mtime))
        if (st.st_dev, st.st_ino) not in seen:
            seen.add((st.st_dev, st.st_ino))
            total += st.st_blocks * 512
        if is_dir:
            try:
                stack.extend(e.path for e in os.scandir(p))
            except OSError:
                pass
    return total, newest


def profiles(target_root):
    """Cargo profile directories (debug/, release/, ...) under target_root."""
    for root, dirs, files in os.walk(target_root):
        if ".fingerprint" in dirs or ".cargo-lock" in files:
            dirs[:] = []
            yield root


def units(profile, seen):
    """(incremental, build) units of one profile: [(last_used, bytes, [paths])].

    A build unit is every output sharing one hash, last used when cargo last read
    its fingerprint. Its fingerprint goes first in the path list, so a unit cut
    short mid-removal is rebuilt, never trusted.
    """
    incremental = []
    inc = os.path.join(profile, "incremental")
    for e in os.scandir(inc) if os.path.isdir(inc) else []:
        size, used = usage(e.path, seen)
        incremental.append((used, size, [e.path]))
    groups = {}
    build_dir = os.path.join(profile, "build")
    for pkg in os.scandir(build_dir) if os.path.isdir(build_dir) else []:
        for e in os.scandir(pkg.path) if pkg.is_dir(follow_symlinks=False) else []:
            fingerprint = os.path.join(e.path, "fingerprint")
            if HASH_DIR.match(e.name) and os.path.isdir(fingerprint):
                size, _ = usage(e.path, seen)
                used = usage(fingerprint, set())[1]
                groups[e.name] = {"used": used, "fp_used": used, "size": size,
                                  "paths": [fingerprint, e.path]}
    for sub in (".fingerprint", "deps", "build", "examples"):
        d = os.path.join(profile, sub)
        if not os.path.isdir(d):
            continue
        for e in os.scandir(d):
            m = UNIT_HASH.search(e.name)
            if not m:
                continue
            size, used = usage(e.path, seen)
            g = groups.setdefault(m.group(1), {"used": 0.0, "fp_used": None, "size": 0, "paths": []})
            g["size"] += size
            g["used"] = max(g["used"], used)
            if sub == ".fingerprint":
                g["fp_used"] = used
                g["paths"].insert(0, e.path)
            else:
                g["paths"].append(e.path)
    build = [
        (g["fp_used"] if g["fp_used"] is not None else g["used"], g["size"], g["paths"])
        for g in groups.values()
    ]
    return incremental, build


def remove(path):
    if os.path.isdir(path) and not os.path.islink(path):
        shutil.rmtree(path, ignore_errors=True)
    else:
        try:
            os.remove(path)
        except OSError:
            pass


def trim(max_gb, force=False):
    """Evict least recently used units until the cache is under TRIM_TO * max_gb.

    The caller holds the lock. Returns the bytes freed.
    """
    try:
        with open(TRIM_STATE) as f:
            state = json.load(f)
    except (OSError, ValueError):
        state = {}
    if not force and time.time() - state.get("checked_at", 0) < TRIM_EVERY_S:
        return 0
    limit = max_gb * 1024**3
    seen = set()
    target = os.path.join(CACHE, "target")
    incremental, build = [], []
    for profile in profiles(target) if os.path.isdir(target) else []:
        i, b = units(profile, seen)
        incremental += i
        build += b
    in_units = {p for u in incremental + build for p in u[2]}
    total = usage(CACHE, seen, in_units)[0] + sum(u[1] for u in incremental + build)
    freed = 0
    if total > limit:
        goal = total - TRIM_TO * limit
        # Incremental state only speeds up recompiling changed crates: it goes first.
        for _used, size, paths in sorted(incremental) + sorted(build):
            if freed >= goal:
                break
            for p in paths:
                remove(p)
            freed += size
        gb = 1024**3
        print(
            f"homerunner-build-cache: {total / gb:.1f} GiB over the {max_gb} GiB limit; "
            f"evicted {freed / gb:.1f} GiB of least recently used build output",
            file=sys.stderr,
        )
        if freed < goal:
            print("homerunner-build-cache: nothing left to evict; keeping the rest", file=sys.stderr)
    tmp = TRIM_STATE + ".tmp"
    with open(tmp, "w") as f:
        json.dump({"checked_at": time.time(), "bytes": total - freed}, f)
    os.replace(tmp, TRIM_STATE)
    return freed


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
    # Likewise a directory holding a change: its tree in HEAD isn't what the job built.
    # Untracked and ignored entries count: one the next checkout lacks changes its
    # directory's listing, and only the directory's mtime would show that to cargo.
    # (This includes target/ links, which costs only their parents' own mtimes.)
    untracked = subprocess.run(
        ["git", "-C", root, "ls-files", "--others", "--directory", "-z"],
        check=True,
        capture_output=True,
    ).stdout.split(b"\0")
    changed |= {os.fsdecode(p).rstrip("/") for p in untracked if p}
    touched = set()
    for path in changed:
        while path:
            path = os.path.dirname(path)
            touched.add(path or ".")
    dirs = {}
    for path, tree in tracked_dirs(root).items():
        if path in touched:
            continue
        try:
            st = os.lstat(os.path.join(root, path))
        except OSError:
            continue
        dirs[path] = [tree, st.st_mtime_ns]
    tmp = RECORD + ".tmp"
    with open(tmp, "w") as f:
        json.dump({"root": root, "files": files, "dirs": dirs}, f)
    os.replace(tmp, RECORD)


def main():
    if not CACHE or not os.path.isdir(CACHE):
        if sys.argv[1:2] != ["--save"]:
            print("homerunner-build-cache: no HOMERUNNER_BUILD_CACHE here; building from scratch")
        return 0
    if sys.argv[1:2] == ["--trim"]:
        # The entrypoint already holds the lock for us (inherited fd), so no locking here.
        try:
            trim(float(sys.argv[2]), force="--force" in sys.argv[3:])
        except Exception as e:  # a trim must never keep the runner from starting
            print(f"homerunner-build-cache: trim failed ({e})", file=sys.stderr)
        return 0
    _lock = lock_cache()  # held until exit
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
