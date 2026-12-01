#!/usr/bin/env python3
"""Measure worktree creation and first clean status on a numbered source fixture."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from threading import Barrier
import time


def invoke(args, cwd, env):
    out = subprocess.run(args, cwd=cwd, env=env, stdout=subprocess.PIPE,
                         stderr=subprocess.PIPE, check=False)
    if out.returncode:
        raise RuntimeError(f"{args[0]} {args[1]} exited {out.returncode}: "
                           f"{out.stderr[-1500:].decode(errors='replace')}")
    return out.stdout


def mounts_under(root):
    for row in Path("/proc/self/mountinfo").read_bytes().splitlines():
        encoded = row.split(b" ")[4]
        path = re.sub(rb"\\([0-7]{3})", lambda m: bytes([int(m[1], 8)]), encoded)
        if Path(os.fsdecode(path)).is_relative_to(root):
            return True
    return False


def stats(values):
    values = sorted(values)
    return {f"p{q}": round(values[math.ceil(len(values) * q / 100) - 1], 1)
            for q in (50, 95)}


def wave(root, seed, tools, program, jobs, backend, cache, env):
    case = Path(tempfile.mkdtemp(dir=root))
    repo = case / "repo"
    git = tools["native"]
    invoke([git, "clone", "-q", "--no-hardlinks", seed, repo], case, env)
    if program == "cowtree":
        invoke([tools["cowtree"], "enable"], repo, env)

    def add(n):
        wt = case / f"wt-{n}"
        branch = f"bench/{n}"
        if program == "native":
            argv = [git, "worktree", "add", "-q", "-b", branch, wt, "HEAD"]
        elif program == "upstream":
            argv = [tools["upstream"], "--json", "add", branch, "--path", wt]
        else:
            argv = [tools["cowtree"], "--json", "add", "--git-only", "-b", branch, wt, "HEAD"]
        start = time.monotonic_ns()
        out = invoke(argv, repo, env)
        after_add = time.monotonic_ns()
        if program != "native":
            data = json.loads(out)
            used = data["mode"] if program == "upstream" else data["backend"]
            if used != {"checkout": "git-checkout", "overlay": "overlay"}[backend]:
                raise RuntimeError(f"{program} unexpectedly used backend {used}")
        status_start = time.monotonic_ns()
        status = invoke([git, "status", "--porcelain", "-z"], wt, env)
        done = time.monotonic_ns()
        if status:
            raise RuntimeError(f"initial status dirty at {wt}")
        return [(after_add - start) / 1e6, (done - status_start) / 1e6, (done - start) / 1e6]

    def retire(n):
        wt = case / f"wt-{n}"
        if program == "native":
            argv = [git, "worktree", "remove", wt]
        else:
            argv = [tools[program], "remove", wt]
        invoke(argv, repo, env)

    if cache == "warm":
        add("primer")
        retire("primer")
    gate = Barrier(jobs)
    def job(n):
        gate.wait()
        return add(n)
    with ThreadPoolExecutor(max_workers=jobs) as pool:
        values = list(pool.map(job, range(jobs)))
    # Keep lifecycle and archive cleanup outside all timing intervals.
    for n in range(jobs):
        retire(n)
    if mounts_under(case):
        raise RuntimeError(f"mount remains under {case}; preserved benchmark fixture")
    shutil.rmtree(case)
    return values


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--git", default=shutil.which("git"))
    p.add_argument("--upstream", required=True, type=Path)
    p.add_argument("--cowtree", required=True, type=Path)
    p.add_argument("--files", type=int, default=256)
    p.add_argument("--bytes", type=int, default=512)
    p.add_argument("--samples", type=int, default=3)
    p.add_argument("--jobs", nargs="+", type=int, default=[1, 5, 20])
    p.add_argument("--backend", choices=["checkout", "overlay"], default="checkout")
    p.add_argument("--cache", choices=["cold", "warm"], default="cold")
    args = p.parse_args()
    if args.files < 1 or args.bytes < 16 or args.samples < 1 or min(args.jobs) < 1:
        p.error("positive sample, job and file counts and at least 16 bytes per file required")
    root = Path(tempfile.mkdtemp(prefix="cowtree-source-bench-")).resolve()
    completed = False
    try:
        # Copy binaries once so a concurrent developer build cannot change the input.
        tools = {"native": str(Path(args.git).resolve())}
        for label, src in [("upstream", args.upstream), ("cowtree", args.cowtree)]:
            tools[label] = str(root / label)
            shutil.copy2(src, tools[label])
        seed = root / "seed"
        seed.mkdir()
        env = {"PATH": os.environ["PATH"], "HOME": str(root), "LANG": "C",
               "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
               "GIT_AUTHOR_NAME": "Fixture", "GIT_COMMITTER_NAME": "Fixture",
               "GIT_AUTHOR_EMAIL": "fixture@invalid", "GIT_COMMITTER_EMAIL": "fixture@invalid",
               "SIMGIT_POPULATE": args.backend, "CI": "1"}
        git = tools["native"]
        invoke([git, "init", "-q", "-b", "main"], seed, env)
        for i in range(args.files):
            path = seed / str(i % 16) / f"{i:08d}.txt"
            path.parent.mkdir(exist_ok=True)
            text = f"{i:016x}".encode()
            path.write_bytes((text * math.ceil(args.bytes / 16))[:args.bytes])
        invoke([git, "add", "."], seed, env)
        invoke([git, "commit", "-qm", "numbered source fixture"], seed, env)
        meta = {"files": args.files, "bytes_per_file": args.bytes, "waves": args.samples,
                "backend": args.backend, "source_cache": args.cache,
                "kernel": platform.release(), "arch": platform.machine(),
                "git": invoke([git, "--version"], seed, env).decode().strip(),
                "filesystem": invoke(["stat", "-f", "-c", "%T", root], seed, env).decode().strip(),
                "cpu_affinity_count": len(os.sched_getaffinity(0)),
                "load_start": os.getloadavg(),
                "executable_sha256": {k: hashlib.sha256(Path(v).read_bytes()).hexdigest()
                                      for k, v in tools.items()}}
        if args.backend == "overlay":
            meta["helper"] = invoke(["fuse-overlayfs", "--version"], seed, env).decode().strip()
        rows = []
        for jobs in args.jobs:
            batches = {k: [] for k in tools}
            for sample in range(args.samples):
                order = list(tools)
                for label in order[sample % 3:] + order[:sample % 3]:
                    batches[label].extend(wave(root, seed, tools, label, jobs,
                                               args.backend, args.cache, env))
            for name, samples in batches.items():
                rows.append({"program": name, "jobs": jobs, "n": len(samples),
                             "add_ms": stats([v[0] for v in samples]),
                             "first_status_ms": stats([v[1] for v in samples]),
                             "add_through_status_ms": stats([v[2] for v in samples])})
        print(json.dumps({"conditions": meta, "load_end": os.getloadavg(), "rows": rows}, indent=2))
        completed = True
    finally:
        if not mounts_under(root):
            shutil.rmtree(root)
        elif not completed:
            print(f"Preserved fixture with live mount at {root}", file=sys.stderr)


if __name__ == "__main__":
    main()
