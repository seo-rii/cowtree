#!/usr/bin/env python3
"""Exercise Bun's real package cache, frozen patches, and orphan postinstall on Linux."""
import base64
import contextlib
import hashlib
import http.server
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import threading
import time


@contextlib.contextmanager
def registry():
    package = {"name": "fixture-pkg", "version": "1.0.0", "main": "index.js"}
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w:gz") as tar:
        for name, content in {"package.json": json.dumps(package),
                              "index.js": "module.exports = 'registry';\n"}.items():
            raw = content.encode()
            header = tarfile.TarInfo("package/" + name)
            header.size = len(raw)
            tar.addfile(header, io.BytesIO(raw))
    archive = data.getvalue()

    class Registry(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/fixture-pkg":
                payload = json.dumps({"name": "fixture-pkg", "dist-tags": {"latest": "1.0.0"},
                                      "versions": {"1.0.0": package}}).encode()
            elif self.path == "/fixture-pkg.tgz":
                payload = archive
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *_):
            pass

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
        url = f"http://127.0.0.1:{server.server_port}"
        package["dist"] = {"tarball": url + "/fixture-pkg.tgz",
                           "integrity": "sha512-" + base64.b64encode(hashlib.sha512(archive).digest()).decode()}
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield url
        finally:
            server.shutdown()
            thread.join()


def patch(value):
    return ("diff --git a/index.js b/index.js\n--- a/index.js\n+++ b/index.js\n"
            "@@ -1 +1 @@\n-module.exports = 'registry';\n"
            f"+module.exports = '{value}';\n")


def exercise(binary, root, url):
    home = root / "home"
    home.mkdir()
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "SIMGIT_POPULATE": "checkout",
           "GIT_CONFIG_NOSYSTEM": "1", "NO_COLOR": "1"}
    repo = root / "repo"
    repo.mkdir()

    def run(*args, cwd=repo, ok=True):
        p = subprocess.run(args, cwd=cwd, env=env, capture_output=True, timeout=45)
        if (p.returncode == 0) != ok:
            raise AssertionError((args, p.returncode, p.stderr.decode(errors="replace")))
        return p

    def commit():
        run("git", "add", ".")
        run("git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
            "commit", "-qm", "fixture")

    pkg = {"name": "project", "dependencies": {"fixture-pkg": "1.0.0"}}
    (repo / "package.json").write_text(json.dumps(pkg))
    (repo / "bunfig.toml").write_text(f'[install]\nregistry = "{url}"\n')
    (repo / ".gitignore").write_text("node_modules\nstarted\nrelease\n")
    run("git", "init", "-q")
    run("bun", "install", "--lockfile-only")
    commit()
    run(binary, "enable", "--preset", "bun-sveltekit")
    a, b = root / "a", root / "b"
    rel = Path("node_modules/fixture-pkg/index.js")
    for wt in (a, b):
        run(binary, "add", "--detach", wt)
        run(binary, "run", wt, "--", "bun", "ci", "--force")
    original = (b / rel).read_bytes()
    assert not os.path.samefile(a / rel, b / rel), "bun ci shared a writable inode across worktrees"
    (a / rel).write_bytes(b"changed by A")
    assert (b / rel).read_bytes() == original
    run("bun", "install", "--frozen-lockfile")
    assert (repo / rel).read_bytes() == original

    patches = repo / "patches"
    patches.mkdir()
    (patches / "pkg.patch").write_text(patch("first"))
    pkg["patchedDependencies"] = {"fixture-pkg@1.0.0": "patches/pkg.patch"}
    (repo / "package.json").write_text(json.dumps(pkg))
    run("bun", "install", "--lockfile-only")
    commit()
    run(binary, "enable", "--preset", "bun-sveltekit")
    target = root / "patched"
    run(binary, "add", "--detach", target)
    assert "first" in (target / rel).read_text()
    (target / "patches/pkg.patch").write_text(patch("second"))
    assert json.loads(run(binary, "--json", "status", target).stdout)[0]["environment_readiness"] == "stale"
    run(binary, "prepare", target)
    assert "second" in (target / rel).read_text()

    pkg["scripts"] = {"postinstall": "python3 hold.py"}
    (repo / "package.json").write_text(json.dumps(pkg))
    (repo / "hold.py").write_text(
        "from pathlib import Path\nimport os,time\n"
        "with Path('started').open('a') as f: f.write(str(os.getpid())+'\\n')\n"
        "for _ in range(300):\n if Path('release').exists(): break\n time.sleep(.1)\n")
    commit()
    run(binary, "enable", "--preset", "bun-sveltekit")
    held = root / "held"
    with (root / "install.log").open("wb") as log:
        proc = subprocess.Popen([binary, "add", "--detach", held], cwd=repo, env=env,
                                stdout=log, stderr=log)
        try:
            until = time.monotonic() + 20
            while not (held / "started").is_file():
                if time.monotonic() >= until or proc.poll() is not None:
                    raise RuntimeError((root / "install.log").read_text())
                time.sleep(.05)
            proc.kill()
            proc.wait(timeout=10)
            result = run(binary, "prepare", held, ok=False)
            assert b"CWT_WORKSPACE_BUSY" in result.stderr
            assert len((held / "started").read_text().splitlines()) == 1
        finally:
            if held.is_dir():
                (held / "release").touch()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
    until = time.monotonic() + 10
    while True:
        p = subprocess.run([binary, "prepare", held], cwd=repo, env=env, capture_output=True)
        if p.returncode == 0:
            break
        if b"CWT_WORKSPACE_BUSY" not in p.stderr or time.monotonic() > until:
            raise RuntimeError(p.stderr.decode())
        time.sleep(.05)
    print("PASS: real Bun ci isolated both worktrees, patch edits changed installed bytes, orphan postinstall held its workspace lock")


def frozen_workspace_inputs(binary, root):
    repo = root / "mask-repo"
    pkg = repo / "packages/fixture"
    pkg.mkdir(parents=True)
    home = root / "mask-home"
    home.mkdir()
    shadow = root / "shadow"
    shadow.mkdir()
    (shadow / "bun").write_text("regular data")
    env = {"PATH": str(shadow) + os.pathsep + os.environ["PATH"], "HOME": str(home),
           "GIT_CONFIG_NOSYSTEM": "1", "SIMGIT_POPULATE": "checkout"}

    def run(*args, cwd=repo, mask=0o022, ok=True):
        result = subprocess.run(args, cwd=cwd, env=env, umask=mask, capture_output=True)
        if result.returncode == 0 and not ok or result.returncode != 0 and ok:
            raise AssertionError((args, result.returncode, result.stderr))
        return result

    (pkg / "package.json").write_text('{"name":"fixture-pkg","version":"1.0.0"}')
    (repo / "package.json").write_text(json.dumps({"name": "root", "workspaces": ["packages/*"],
        "dependencies": {"fixture-pkg": "workspace:*"}}))
    (repo / ".gitignore").write_text("node_modules/\npackages/scratch/\n")
    run("git", "init", "-q")
    run("bun", "install", "--lockfile-only")
    run("git", "add", ".")
    run("git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "init")
    run(binary, "enable", "--preset", "bun-sveltekit")
    keys = []
    for name, mask in [("open", 0o022), ("private", 0o077), ("private-warm", 0o077)]:
        target = root / name
        row = json.loads(run(binary, "--json", "add", "--detach", target, mask=mask).stdout)
        assert (target / "node_modules").stat().st_mode & 0o777 == 0o777 & ~mask
        assert row["dependency_snapshot"], row
        keys.append(row["dependency_snapshot"])
    assert keys[0] != keys[1] == keys[2], keys
    target = root / "open"
    extra = target / "packages/scratch"
    extra.mkdir()
    (extra / "package.json").write_text('{"name":"new-workspace","version":"1.0.0"}')
    run("bun", "install", "--frozen-lockfile", "--backend", "copyfile", cwd=target, ok=False)
    assert json.loads(run(binary, "--json", "status", target).stdout)[0]["environment_readiness"] == "stale"
    assert b"missing from the frozen lockfile" in run(binary, "prepare", target, ok=False).stderr
    # Bun brace alternatives are not Git pathspec syntax. Nested alternatives
    # must detect a new package without trying to parse unrelated fixtures.
    manifest = json.loads((repo / "package.json").read_text())
    manifest["workspaces"] = ["{packages,{apps,tools}}/*"]
    (repo / "package.json").write_text(json.dumps(manifest))
    run("bun", "install", "--lockfile-only")
    run("git", "add", "package.json", "bun.lock")
    run("git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "brace workspaces")
    run(binary, "enable", "--preset", "bun-sveltekit")
    brace = root / "brace"
    run(binary, "add", "--detach", brace)
    bogus = brace / "fixtures" / os.fsdecode(b"broken-\xff") / "package.json"
    bogus.parent.mkdir(parents=True)
    bogus.write_text("{ broken")
    assert json.loads(run(binary, "--json", "status", brace).stdout)[0]["environment_readiness"] == "ready"
    extra = brace / "apps/new/package.json"
    extra.parent.mkdir(parents=True)
    extra.write_text('{"name":"new-workspace","version":"1.0.0"}')
    run("bun", "install", "--frozen-lockfile", "--backend", "copyfile", cwd=brace, ok=False)
    assert json.loads(run(binary, "--json", "status", brace).stdout)[0]["environment_readiness"] == "stale"
    assert b"missing from the frozen lockfile" in run(binary, "prepare", brace, ok=False).stderr
    extra.unlink()
    run("bun", "install", "--frozen-lockfile", "--backend", "copyfile", cwd=brace)
    run(binary, "prepare", brace)
    print("PASS: Bun PATH lookup, umask-specific snapshots, and ignored declared workspaces")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="cowtree-bun-regressions-") as directory, registry() as url:
        binary = str(Path(sys.argv[1]).resolve())
        exercise(binary, Path(directory), url)
        frozen_workspace_inputs(binary, Path(directory))
