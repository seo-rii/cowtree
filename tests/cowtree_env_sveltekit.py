#!/usr/bin/env python3
"""Exercise a pinned SvelteKit project in real worktrees, including browser HMR.

Usage: python3 tests/cowtree_env_sveltekit.py /path/to/cowtree
Requires Git, Bun, Node, a reachable npm registry, and Playwright Chromium.
All install, user-state, and cache writes land in the temporary fixture.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from urllib.request import urlopen

from playwright.sync_api import Error as BrowserError, sync_playwright


def exercise(binary, root, custom_out_dir=False):
    project = root / "project"
    project.mkdir()
    home = root / "home"
    home.mkdir()
    env = {"PATH": os.environ["PATH"], "HOME": str(home)}

    if "SIMGIT_POPULATE" in os.environ:
        env["SIMGIT_POPULATE"] = os.environ["SIMGIT_POPULATE"]

    def run(*args, cwd=project):
        return subprocess.run(args, cwd=cwd, env=env, check=True, text=True,
                              stdout=subprocess.PIPE).stdout

    manifest = {
        "name": "cowtree-sveltekit-fixture", "private": True, "type": "module",
        "scripts": {"check": "svelte-check --tsconfig ./tsconfig.json",
                    "dev": "vite dev", "prepare": "svelte-kit sync"},
        "devDependencies": {
            "@sveltejs/kit": "2.48.5", "@sveltejs/vite-plugin-svelte": "6.2.1",
            "svelte": "5.46.1", "svelte-check": "4.3.4", "typescript": "5.9.3",
            "vite": "7.2.2", "@types/node": "24.10.1",
        },
    }
    files = {
        "package.json": json.dumps(manifest),
        ".gitignore": "node_modules\n.svelte-kit\n",
        "tsconfig.json": '{"extends":"./.svelte-kit/tsconfig.json","compilerOptions":{"skipLibCheck":true,"moduleResolution":"bundler"}}',
        "svelte.config.js": "export default {};",
        "vite.config.js": "import {sveltekit} from '@sveltejs/kit/vite'; export default {plugins:[sveltekit()]};",
        "src/app.html": "<html lang='en'><head>%sveltekit.head%</head><body><div>%sveltekit.body%</div></body></html>",
        "src/routes/+page.svelte": "<script>import {onMount} from 'svelte'; onMount(() => document.body.dataset.mounted='yes');</script><h1>first version</h1>",
    }
    routes = "src/routes"
    if custom_out_dir:
        env["PUBLIC_COWTREE_FIXTURE"] = "example"
        files["src/env-check.ts"] = "export {PUBLIC_COWTREE_FIXTURE} from '$env/static/public';"
        routes = "app/pages"
        files[routes + "/+page.svelte"] = files.pop("src/routes/+page.svelte")
        files["svelte.config.js"] = 'export default {kit:{outDir:"custom-kit",files:{routes:"app/pages",params:"app/matchers"}}};'
        # Kit 2.48 does not add a customized matcher directory to Vite's
        # serving allowlist. The client imports this module during hydration.
        files["vite.config.js"] = (
            "import {sveltekit} from '@sveltejs/kit/vite'; import {fileURLToPath} from 'node:url'; "
            "export default {plugins:[sveltekit()],server:{fs:{allow:[fileURLToPath(new URL('./app/matchers',import.meta.url))]}}};"
        )
        files["tsconfig.json"] = files["tsconfig.json"].replace(".svelte-kit", "custom-kit")
        files[".gitignore"] += "custom-kit\n.env.*.local\n"
        files["app/matchers/count.ts"] = "export const match = (s: string) => /^[0-9]+$/.test(s);"
        files[routes + "/[n=count]/+page.svelte"] = "<p>Number</p>"
        files[routes + "/[n=count]/+page.ts"] = (
            "import type {PageLoad} from './$types'; export const load: PageLoad = () => ({n: 1});"
        )
    for rel, value in files.items():
        path = project / rel
        path.parent.mkdir(exist_ok=True, parents=True)
        path.write_text(value)
    run("git", "init", "-q")
    run("bun", "install", "--lockfile-only", "--ignore-scripts")
    run("git", "add", ".")
    run("git", "-c", "user.email=test@example.invalid", "-c", "user.name=Test", "commit", "-qm", "fixture")
    run(binary, "enable", "--preset", "bun-sveltekit")
    observations = []
    for name in ["native", "cold", "warm"]:
        target = root / name
        start = time.monotonic()
        if name == "native":
            run("git", "worktree", "add", "-q", "--detach", target)
            run("bun", "install", "--frozen-lockfile", "--backend", "copyfile", cwd=target)
            record = {"backend": "git", "dependency_snapshot": None}
        else:
            result = run(binary, "--json", "add", "--detach", target)
            record = json.loads(result)
            if name == "warm" and env.get("SIMGIT_POPULATE") == "overlay":
                assert "overlay" in record["backend"], record
                admin = Path(run("git", "rev-parse", "--absolute-git-dir", cwd=target).strip())
                assert record["dependency_snapshot"] == (admin / "cowtree-dependency-lower").read_text()
        ready = time.monotonic()
        run("bun", "run", "check", cwd=target)
        observations.append({
            "scenario": name, "backend": record.get("backend"),
            "dependency_snapshot": record.get("dependency_snapshot"),
            "ready_s": round(ready - start, 3),
            "first_check_s": round(time.monotonic() - start, 3),
        })

        check_dev(target, env, observations[-1], start, files[routes + "/+page.svelte"], routes)
    assert (root / "cold" / routes / "+page.svelte").read_text() == files[routes + "/+page.svelte"]
    if custom_out_dir:
        target = root / "warm"
        generated = target / "custom-kit/tsconfig.json"
        assert generated.is_file()
        generated.unlink()
        assert json.loads(run(binary, "--json", "status", target))[0]["environment_readiness"] == "stale"
        run(binary, "prepare", target)
        assert generated.is_file()
        ambient = target / "custom-kit/ambient.d.ts"
        ambient.unlink()
        tsc = target / "node_modules/.bin/tsc"
        broken = subprocess.run([tsc, "--noEmit"], cwd=target, env=env, capture_output=True)
        assert broken.returncode and b"$env/static/public" in broken.stdout, broken
        assert json.loads(run(binary, "--json", "status", target))[0]["environment_readiness"] == "stale"
        run(binary, "prepare", target)
        assert ambient.is_file()
        run(tsc, "--noEmit", cwd=target)
        env["PUBLIC_COWTREE_NEW"] = "ordinary"
        assert json.loads(run(binary, "--json", "status", target))[0]["environment_readiness"] == "stale"
        run(binary, "prepare", target)
        assert "export const PUBLIC_COWTREE_NEW" in ambient.read_text()
        env["PUBLIC_COWTREE_NEW"] = "new value of the same type"
        assert json.loads(run(binary, "--json", "status", target))[0]["environment_readiness"] == "ready"
        del env["PUBLIC_COWTREE_NEW"]
        local_env = target / ".env.development.local"
        local_env.write_text("PUBLIC_COWTREE_MODE_LOCAL=example\n")
        run(binary, "prepare", target)
        assert "export const PUBLIC_COWTREE_MODE_LOCAL" in ambient.read_text()
        assert "export const PUBLIC_COWTREE_NEW" not in ambient.read_text()
        local_env.unlink()
        run(binary, "prepare", target)
        assert "export const PUBLIC_COWTREE_MODE_LOCAL" not in ambient.read_text()
        shop = target / routes / "shop" / "+page.svelte"
        shop.parent.mkdir()
        shop.write_text("<h1>Shop</h1>")
        assert json.loads(run(binary, "--json", "status", target))[0]["environment_readiness"] == "stale"
        run(binary, "prepare", target)
        shop_types = target / "custom-kit/types" / routes / "shop/$types.d.ts"
        assert shop_types.is_file()
        shop_types.unlink()
        assert json.loads(run(binary, "--json", "status", target))[0]["environment_readiness"] == "stale"
        run(binary, "prepare", target)
        assert shop_types.is_file()
        # Kit may also discover an added route in an already running dev
        # session, before the next managed prepare sees its new declaration.
        editor_route = target / routes / "editor" / "+page.svelte"
        editor_route.parent.mkdir()
        editor_route.write_text("<p>Editor</p>")
        run(target / "node_modules/.bin/svelte-kit", "sync", cwd=target)
        editor_types = target / "custom-kit/types" / routes / "editor/$types.d.ts"
        assert editor_types.is_file()
        run(binary, "prepare", target)
        assert editor_types.is_file()
        proxy = target / "custom-kit/types" / routes / "[n=count]/proxy+page.ts"
        assert "import('./proxy+page.js')" in (proxy.parent / "$types.d.ts").read_text()
        user_file = proxy.parent / "proxy+notes.ts"
        # Kit can rewrite an entire route even while all files in its
        # previous receipt still exist. Exercise in-place edits and a move.
        route_source = target / routes / "[n=count]"
        page = route_source / "+page.ts"
        user_file.write_text("// private notes")
        page.write_text(page.read_text() + "\n// changed route input")
        refused = subprocess.run([binary, "prepare", target], cwd=project, env=env, capture_output=True)
        assert refused.returncode and b"proxy+notes.ts" in refused.stderr
        assert user_file.read_text() == "// private notes" and proxy.is_file()
        moved = route_source.with_name("changed-route")
        shutil.move(route_source, moved)
        refused = subprocess.run([binary, "prepare", target], cwd=project, env=env, capture_output=True)
        assert refused.returncode and b"proxy+notes.ts" in refused.stderr
        assert user_file.read_text() == "// private notes" and proxy.is_file()
        shutil.move(moved, route_source)
        user_file.unlink()
        run(binary, "prepare", target)
        user_file.write_text("// private notes")
        proxy.unlink()
        assert json.loads(run(binary, "--json", "status", target))[0]["environment_readiness"] == "stale"
        preserve = subprocess.run([binary, "prepare", target], cwd=project, env=env, capture_output=True)
        assert preserve.returncode and b"proxy+notes.ts" in preserve.stderr
        assert user_file.read_text() == "// private notes"
        user_file.rename(target / "saved-notes.ts")
        run(binary, "prepare", target)
        assert proxy.is_file()
        assert json.loads(run(binary, "--json", "status", target))[0]["environment_readiness"] == "ready"
        run(tsc, "--noEmit", cwd=target)
        # Layout 3 recorded $types.d.ts but omitted its load proxy.
        admin = Path(run("git", "rev-parse", "--absolute-git-dir", cwd=target).strip())
        receipt = admin / "cowtree-environment.json"
        def legacy_receipt():
            saved = json.loads(receipt.read_text())
            saved["layout"] = 3
            saved["required_files"].remove(str(proxy.relative_to(target)))
            receipt.write_text(json.dumps(saved))
        legacy_receipt()
        run(binary, "prepare", target)
        assert json.loads(receipt.read_text())["layout"] == 4
        for layout in (3, 4):
            if layout == 3:
                legacy_receipt()
            proxy.unlink()
            (target / "custom-kit/types/route_meta_data.json").unlink()
            user_file.write_text("// preserve across repair")
            protect = subprocess.run([binary, "prepare", target], cwd=project, env=env, capture_output=True)
            assert protect.returncode and b"proxy+notes.ts" in protect.stderr
            assert user_file.read_text() == "// preserve across repair" and not proxy.exists()
            user_file.unlink()
            run(binary, "prepare", target)
            assert proxy.is_file() and json.loads(receipt.read_text())["layout"] == 4
        matcher = target / "app/matchers/count.ts"
        matcher.unlink()
        assert json.loads(run(binary, "--json", "status", target))[0]["environment_readiness"] == "stale"
        failed = subprocess.run([binary, "prepare", target], cwd=project, env=env, capture_output=True)
        assert failed.returncode and b"CWT_ENVIRONMENT_FAILED" in failed.stderr
        matcher.write_text(files["app/matchers/count.ts"])
        run(binary, "prepare", target)
        run("bun", "run", "check", cwd=target)
    return observations


def check_dev(target, env, row, creation_started, original_page, routes):
    warm = target
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    url = f"http://127.0.0.1:{port}"
    if sys.platform.startswith("linux"):
        # Adopt children of the Bun launcher so shutdown can wait for Vite and
        # esbuild to finish writing their caches before the fixture ejects.
        import ctypes
        libc = ctypes.CDLL(None, use_errno=True)
        if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
            raise OSError(ctypes.get_errno(), "set child subreaper")
    start = time.monotonic()
    server = subprocess.Popen(["bun", "run", "dev", "--host", "127.0.0.1", "--port", str(port),
                               "--strictPort"], cwd=warm, env=env, start_new_session=True,
                              stdout=subprocess.DEVNULL)
    try:
        while time.monotonic() - start < 60 and server.poll() is None:
            try:
                with urlopen(url, timeout=1) as response:
                    if response.status == 200:
                        break
            except OSError:
                time.sleep(.1)
        if server.poll() is not None or time.monotonic() - start >= 60:
            raise RuntimeError("dev server did not become ready")
        row["dev_ready_s"] = round(time.monotonic() - start, 3)
        row["first_dev_s"] = round(time.monotonic() - creation_started, 3)
        if row["scenario"] != "warm":
            return
        with sync_playwright() as playwright:
            browser = playwright.chromium.launch()
            page = browser.new_page()
            page.on("pageerror", lambda error: print("Browser error:", error, flush=True))
            page.on("console", lambda message: print("Browser:", message.text, flush=True) if message.type=="error" else None)
            network_changes = []
            page.on("requestfailed", lambda request: network_changes.append(request.url)
                    if request.failure == "net::ERR_NETWORK_CHANGED" and request.url.startswith(url + "/") else None)
            for attempt in range(2):
                network_changes.clear()
                try:
                    page.goto(url)
                    page.wait_for_selector("h1:text('first version')")
                    page.wait_for_selector("body[data-mounted=yes]")
                    break
                except BrowserError:
                    if attempt or not network_changes:
                        raise
                    print("Retrying initial hydration after Chromium ERR_NETWORK_CHANGED", file=sys.stderr)

            page.evaluate("window.hmrStayedOnPage = true")
            start = time.monotonic()
            (warm / routes / "+page.svelte").write_text(original_page.replace("first version","updated version"))
            page.wait_for_selector("h1:text('updated version')", timeout=15000)
            assert page.evaluate("window.hmrStayedOnPage"), "full navigation during HMR"
            row["hmr_s"] = round(time.monotonic() - start, 3)
            browser.close()
    finally:
        if server.poll() is None:
            os.killpg(server.pid, signal.SIGTERM)
        server.wait(timeout=10)
        if sys.platform.startswith("linux"):
            deadline = time.monotonic() + 10
            while True:
                try:
                    child, _ = os.waitpid(-server.pid, os.WNOHANG)
                except ChildProcessError:
                    break
                if child == 0:
                    if time.monotonic() >= deadline:
                        raise RuntimeError("development server descendants are still running")
                    time.sleep(.05)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("--custom-out-dir", action="store_true")
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(prefix="cowtree-kit-"))
    binary = str(args.binary.resolve())
    try:
        print(json.dumps(exercise(binary, root, args.custom_out_dir), indent=2))
    finally:
        for name in ("cold", "warm"):
            path = root / name
            if os.path.ismount(path):
                command = [binary, "eject", path]
                options = {"cwd": root / "project",
                           "env": {"PATH": os.environ["PATH"], "HOME": str(root / "home")}}
                result = subprocess.run(command, stderr=subprocess.PIPE, **options)
                sys.stderr.buffer.write(result.stderr)
                retryable = (b"workspace contents changed during eject copy",
                             b"overlay upper changed during eject copy",
                             b"Git index changed during eject copy")
                if (result.returncode and b"CWT_WORKSPACE_BUSY" in result.stderr
                        and any(reason in result.stderr for reason in retryable)):
                    print("Retrying eject after its source changed", file=sys.stderr)
                    subprocess.run(command, check=True, **options)
                else:
                    result.check_returncode()
        if (root / "project/.git/cowtree").exists() and any(os.path.ismount(root / n) for n in ("cold", "warm")):
            raise RuntimeError(f"preserving mounted fixture {root}")
        shutil.rmtree(root)
