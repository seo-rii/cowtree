#!/usr/bin/env python3
"""Run checkout recipe differentials against actual Linux FUSE mounts."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def check(binary, root):
    repo = root / "repo"
    repo.mkdir()
    env = {**os.environ, "HOME": str(root), "GIT_CONFIG_NOSYSTEM": "1",
           "XDG_STATE_HOME": str(root / "state"), "XDG_CONFIG_HOME": str(root / "cfg")}
    env.pop("SIMGIT_POPULATE", None)

    def run(*args, cwd=repo, force=False, mask=0o022, ok=True, data=None):
        current = dict(env)
        if force:
            current["SIMGIT_POPULATE"] = "overlay"
        out = subprocess.run(args, cwd=cwd, env=current, umask=mask, capture_output=True, input=data)
        assert (out.returncode == 0) == ok, (args, out.stderr, out.stdout)
        return out.stdout

    def git(*args, **kwargs):
        return run("git", *args, **kwargs)

    def add(name, *, cwd=repo, force=True, mask=0o022):
        return json.loads(run(binary, "--json", "add", "--detach", root / name, "HEAD",
                              cwd=cwd, force=force, mask=mask))

    try:
        git("init", "-q", "-b", "main")
        git("config", "user.name", "Test")
        git("config", "user.email", "test@invalid.example")
        (repo / "tracked").write_bytes(b"original\n")
        git("add", ".")
        git("commit", "-qm", "first")
        run(binary, "setup", "--git", shutil.which("git"), "--shim-dir", root / "bin")
        run(binary, "enable")
        # A normal index hook may generate files in the checked-out project.
        # Neither the original checkout nor a sealed baseline may receive them.
        hook = repo / ".git/hooks/post-index-change"
        hook.parent.mkdir(exist_ok=True)
        marker = ".generated-index"
        hook.write_text('#!/bin/sh\nprintf "%s\\n" "$PWD|$1|$2|${GIT_INDEX_FILE-}" >> .generated-index\n')
        hook.chmod(0o755)
        git("worktree", "add", "--detach", root / "hook-native", "HEAD")
        hooked = add("hook-managed", force=False)
        assert hooked["backend"] == "git-checkout"
        for name in ("hook-native", "hook-managed"):
            target = root / name
            assert (target / marker).read_text() == f"{target}|1|0|\n"
        assert not (repo / marker).exists()
        assert not any((repo / ".git/simgit/baselines").rglob(marker))
        hook.unlink()
        recovered = add("hook-removed")
        assert recovered["backend"] == "overlay" and not (root / "hook-removed" / marker).exists()

        first = add("first")
        assert first["backend"] == "overlay"
        assert git("rev-parse", "--verify", "ORIG_HEAD", cwd=root / "first") == git("rev-parse", "HEAD")
        policy_snapshots = {}
        for boolean in ("0", "off", "1", "true"):
            env["GIT_ATTR_NOSYSTEM"] = boolean
            policy_snapshots[boolean] = add("system-attrs-" + boolean)["source_snapshot"]
        del env["GIT_ATTR_NOSYSTEM"]
        assert policy_snapshots["0"] == policy_snapshots["off"]
        assert policy_snapshots["1"] == policy_snapshots["true"]
        assert policy_snapshots["0"] != policy_snapshots["1"]
        restricted = add("restricted", mask=0o077)
        git("worktree", "add", "-q", "--detach", root / "native-mask", mask=0o077)
        assert first["source_snapshot"] != restricted["source_snapshot"]
        assert (root / "restricted/tracked").stat().st_mode == (root / "native-mask/tracked").stat().st_mode
        assert (root / "restricted/tracked").stat().st_mode & 0o077 == 0

        old = git("rev-parse", "HEAD:tracked").strip()
        new = git("hash-object", "-w", "--stdin", data=b"replacement\n").strip()
        git("replace", old, new)
        replaced = add("replaced", force=False)
        git("worktree", "add", "-q", "--detach", root / "native-replace")
        assert replaced["backend"] == "git-checkout"
        assert replaced["source_snapshot"] is None
        assert (root / "replaced/tracked").read_bytes() == (root / "native-replace/tracked").read_bytes() == b"replacement\n"
        git("replace", "-d", old)

        git("config", "extensions.worktreeConfig", "true")
        git("config", "--worktree", "core.autocrlf", "false")
        git("worktree", "add", "-q", "--detach", root / "donor")
        git("config", "--worktree", "core.autocrlf", "true", cwd=root / "donor")
        add("from-linked", cwd=root / "donor")
        git("worktree", "add", "-q", "--detach", root / "native-linked", cwd=root / "donor")
        assert (root / "from-linked/tracked").read_bytes() == (root / "native-linked/tracked").read_bytes() == b"original\r\n"

        # Refusal must precede both registration and branch creation. Automatic
        # backend selection can use any compatible checkout for these entries.
        comma = root / "with,comma"
        run(binary, "add", "-b", "uncreated", comma, "HEAD", force=True, ok=False)
        assert not comma.exists()
        git("show-ref", "--verify", "--quiet", "refs/heads/uncreated", ok=False)
        assert add("with,comma", force=False)["backend"] != "overlay"
        d = repo / "layer"
        d.mkdir()
        (d / ".wh.entry").write_bytes(b"whiteout name")
        (d / "entry").write_bytes(b"regular name")
        git("add", ".")
        git("commit", "-qm", "tracked names")
        run(binary, "add", "-b", "uncreated", root / "uncreated", "HEAD", force=True, ok=False)
        assert not (root / "uncreated").exists()
        git("show-ref", "--verify", "--quiet", "refs/heads/uncreated", ok=False)
        assert add("whiteout", force=False)["backend"] != "overlay"
        assert (root / "whiteout/layer/.wh.entry").read_bytes() == b"whiteout name"
        assert (root / "whiteout/layer/entry").read_bytes() == b"regular name"

        run("fusermount3", "-u", root / "first")
        for flag in ("--dry-run", "-vn", "--dry"):
            run(root / "bin/git", "worktree", "prune", flag)
            assert not os.path.ismount(root / "first")
        for flag in ("-h", "--doesnt-exist", "--dry-run=invalid"):
            run(root / "bin/git", "worktree", "prune", flag, ok=False)
            assert not os.path.ismount(root / "first")
        run(root / "bin/git", "worktree", "prune", "--dry-run", cwd=root / "first", ok=False)
        assert not os.path.ismount(root / "first")
        run(root / "bin/git", "worktree", "prune")
        assert os.path.ismount(root / "first")

        (repo / ".cowtree.toml").write_text('version=1\n[workspace]\nbackend="fuse-overlayfs"\n')
        shim = root / "bin/git"
        run(shim, "worktree", "add", root / "implicit-bad", cwd=repo / "layer", ok=False)
        assert not (root / "implicit-bad").exists()
        git("show-ref", "--verify", "--quiet", "refs/heads/implicit-bad", ok=False)

        # A matching local branch has priority over the incompatible current HEAD.
        git("branch", "eligible", "HEAD^")
        run(shim, "worktree", "add", root / "eligible")
        assert os.path.ismount(root / "eligible")
        assert git("rev-parse", "HEAD", cwd=root / "eligible") == git("rev-parse", "HEAD^")

        # Remote guessing belongs to Git. An incompatible inferred HEAD
        # retains the registration and cannot switch to a native checkout.
        env.pop("GIT_CONFIG_NOSYSTEM", None)  # permit replay with the same plain Git context
        git("remote", "add", "fixture", str(repo))
        git("config", "worktree.guessRemote", "true")
        calls = root / "remote-hook-calls"
        env["COWTREE_TEST_HOOK_LOG"] = str(calls)
        checkout_hook = repo / ".git/hooks/post-checkout"
        checkout_hook.write_text('#!/bin/sh\nprintf "%s\\n" "$PWD" >> "$COWTREE_TEST_HOOK_LOG"\n')
        checkout_hook.chmod(0o755)
        for name in ("from-remote", "from-remote-eject"):
            git("update-ref", "refs/remotes/fixture/" + name, "HEAD")
            run(shim, "worktree", "add", root / name, ok=False)
            assert git("rev-parse", "HEAD", cwd=root / name) == git("rev-parse", "HEAD")
            assert not (root / name / "layer/.wh.entry").exists()
            assert not os.path.ismount(root / name)
        assert not calls.exists()
        retained = root / "from-remote-eject"
        (retained / "user-note").write_text("my notes")
        run(binary, "eject", retained)
        assert (retained / "user-note").read_text() == "my notes"
        assert git("branch", "--show-current", cwd=retained).strip() == b"from-remote-eject"

        target = root / "from-remote"
        old_admin = git("rev-parse", "--absolute-git-dir", cwd=target)
        (repo / ".cowtree.toml").write_text('version=1\n[workspace]\nbackend="git-checkout"\n')
        run(binary, "repair")
        run(binary, "repair")
        assert git("rev-parse", "--absolute-git-dir", cwd=target) == old_admin
        assert (target / "layer/.wh.entry").read_bytes() == b"whiteout name"
        assert calls.read_text().splitlines() == [str(target)]
        run(shim, "worktree", "remove", target)
        assert not target.exists()
        assert git("show-ref", "--verify", "refs/heads/from-remote")
    finally:
        for item in root.iterdir():
            if os.path.ismount(item):
                subprocess.run(["fusermount3", "-u", item], check=True)


if __name__ == "__main__":
    if len(sys.argv) == 3:
        check(Path(sys.argv[1]), Path(sys.argv[2]))
    else:
        with tempfile.TemporaryDirectory(prefix="cowtree-recipes-") as temp:
            subprocess.run(["unshare", "--user", "--map-root-user", "--mount", "--propagation",
                            "private", sys.executable, __file__, Path(sys.argv[1]).resolve(), temp],
                           check=True)
        print("PASS: FUSE checkout recipes, path eligibility, ORIG_HEAD and prune previews")
