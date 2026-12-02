#!/usr/bin/env python3
"""Model-check randomized workspace operations against real Git registrations."""
import argparse
from dataclasses import dataclass
import json
import os
from pathlib import Path
import random
import shutil
import subprocess
import tempfile


@dataclass
class Workspace:
    ephemeral: bool
    locked: bool = False
    edited: bool = False
    ignored: bool = False
    private_ref: bool = False
    reflog_tip: bytes = b""

    def removable(self):
        return not (self.locked or self.edited or self.ignored or self.private_ref or self.reflog_tip)


def campaign(binary, git, root, seed, steps):
    repo = root / "repo"
    repo.mkdir()
    rng = random.Random(seed)
    env = {"PATH": os.environ["PATH"], "HOME": str(root),
           "XDG_STATE_HOME": str(root / "state"), "XDG_CONFIG_HOME": str(root / "config"),
           "SIMGIT_POPULATE": "checkout", "GIT_CONFIG_NOSYSTEM": "1"}
    trace = []

    def run(*args, success=True, cwd=repo):
        result = subprocess.run(args, cwd=cwd, env=env, capture_output=True, timeout=20)
        if (result.returncode == 0) != success:
            raise AssertionError((seed, trace, args, result.returncode, result.stderr))
        return result.stdout

    run(git, "init", "-q")
    (repo / "tracked").write_bytes(b"base")
    (repo / ".gitignore").write_bytes(b"private.log\n")
    run(git, "add", ".")
    run(git, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
        "commit", "-qm", "base")
    shim = root / "bin" / "git"
    run(binary, "setup", "--git", git, "--shim-dir", shim.parent)
    run(binary, "enable")
    slots = [root / f"wt-{i}" for i in range(4)]
    active = {}
    archives = {}
    for step in range(steps):
        path = rng.choice(slots)
        op = rng.choice(["add", "add", "remove", "gc", "edit", "ignore", "restore",
                         "lock", "native-unlock", "repair", "run", "native-remove",
                         "save-ref", "clear-ref", "abandon-commit", "anchor-commit"])
        state = active.get(path)
        trace.append((op, path.name))
        if op == "add":
            ephemeral = rng.choice([False, True])
            flags = ["--ephemeral"] if ephemeral else []
            run(binary, "add", *flags, "--detach", path, "HEAD", success=state is None)
            if state is None:
                active[path] = Workspace(ephemeral)
        elif op == "repair":
            run(binary, "repair")
        elif op == "gc":
            run(binary, "gc")
            active = {p: w for p, w in active.items() if not (w.ephemeral and w.removable())}
        elif op == "remove":
            removable = state is not None and state.removable()
            report = run(binary, "--json", "remove", path, success=removable)
            if removable:
                archives[path] = Path(json.loads(report)["retained_files"])
                del active[path]
        elif op == "run":
            run(binary, "run", path, "--", "true", success=state is not None)
        elif state:
            if op == "native-remove" and state.removable():
                run(git, "worktree", "unlock", path)
                run(git, "worktree", "remove", path)
                observed = json.loads(run(binary, "--json", "status", path))[0]
                assert observed["lifecycle"] == "registration_missing", (seed, trace, observed)
                run(binary, "repair")
                del active[path]
            elif op == "abandon-commit" and not state.reflog_tip:
                base = run(git, "rev-parse", "HEAD", cwd=path).strip()
                tip = run(git, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                          "commit-tree", "HEAD^{tree}", "-p", base, "-m", f"reflog-{seed}-{step}",
                          cwd=path).strip()
                run(git, "update-ref", "HEAD", tip, base, cwd=path)
                run(git, "update-ref", "HEAD", base, tip, cwd=path)
                state.reflog_tip = tip
            elif op == "anchor-commit" and state.reflog_tip:
                run(git, "update-ref", f"refs/heads/saved-{step}", state.reflog_tip, cwd=path)
                state.reflog_tip = b""
            elif op == "save-ref":
                tip = run(git, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                          "commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", f"{seed}-{step}",
                          cwd=path).strip()
                run(git, "update-ref", "refs/worktree/saved", tip, cwd=path)
                state.private_ref = True
            elif op == "clear-ref" and state.private_ref:
                run(git, "update-ref", "-d", "refs/worktree/saved", cwd=path)
                state.private_ref = False
            elif op == "edit":
                (path / "tracked").write_bytes(b"edited")
                state.edited = True
            elif op == "ignore":
                (path / "private.log").write_bytes(b"private")
                state.ignored = True
            elif op == "restore":
                (path / "tracked").write_bytes(b"base")
                (path / "private.log").unlink(missing_ok=True)
                state.edited = state.ignored = False
            elif op == "lock":
                run(shim, "worktree", "unlock" if state.locked else "lock", path)
                state.locked = not state.locked
            elif op == "native-unlock":
                run(git, "worktree", "unlock", path)
                if rng.choice([False, True]):
                    run(binary, "run", path, "--", "true")
                else:
                    run(binary, "repair")
                admin = Path(os.fsdecode(run(git, "rev-parse", "--absolute-git-dir", cwd=path)[:-1]))
                assert (admin / "locked").is_file(), (seed, trace)

        listing = run(git, "worktree", "list", "--porcelain", "-z").split(b"\0")
        for p in slots:
            member = p in active
            if p in archives and member:
                run(git, "rev-parse", "--verify", "HEAD", cwd=archives[p], success=False)
            assert p.exists() == member, (seed, trace, p)
            assert (b"worktree " + os.fsencode(p) in listing) == member, (seed, trace, listing)
            if member:
                w = active[p]
                if w.private_ref:
                    run(git, "rev-parse", "--verify", "refs/worktree/saved^{commit}", cwd=p)
                assert (p / "tracked").read_bytes() == (b"edited" if w.edited else b"base"), (seed, trace)
                assert (p / "private.log").exists() == w.ignored, (seed, trace)
                if w.ignored:
                    assert (p / "private.log").read_bytes() == b"private", (seed, trace)
    print(f"seed={seed} steps={steps} passed", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--seed", type=int, action="append")
    parser.add_argument("--steps", type=int, default=80)
    args = parser.parse_args()
    if args.steps < 1:
        parser.error("--steps must be positive")
    for seed in args.seed or [1951, 9127, 45683, 63179]:
        with tempfile.TemporaryDirectory(prefix="cowtree-model-") as temp:
            campaign(args.binary.resolve(), Path(shutil.which("git")).resolve(), Path(temp),
                     seed, args.steps)
