//! Environment lifecycle through the CLI, plus a real frozen Bun workspace graph.
//! Run the opt-in integration with `cargo test --test cowtree_env -- --ignored`.
use anyhow::{ensure, Context, Result};
use simgit_cli::environment;
use std::{
    env, fs,
    os::unix::fs::{symlink, DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
};
use uuid::Uuid;

fn run(cwd: &Path, name: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(name).current_dir(cwd).args(args).status()?;
    ensure!(status.success(), "{name} {args:?}: {status}");
    Ok(())
}

#[test]
#[ignore = "requires the real Bun package manager"]
fn real_bun_worktree_isolation() -> Result<()> {
    let tmp = env::temp_dir().join(format!("cowtree-bun-test-{}", Uuid::new_v4()));
    fs::create_dir(&tmp)?;
    let test = Command::new(env::current_exe()?)
        .env_clear()
        .env("PATH", env::var_os("PATH").context("missing PATH")?)
        .env("HOME", &tmp)
        .env("COWTREE_ENV_FIXTURE", &tmp)
        .args(["--exact", "bun_fixture", "--nocapture"])
        .status()?;
    fs::remove_dir_all(tmp)?;
    ensure!(test.success(), "Bun fixture failed");
    Ok(())
}

#[test]
fn bun_fixture() -> Result<()> {
    let Some(root) = env::var_os("COWTREE_ENV_FIXTURE").map(PathBuf::from) else {
        return Ok(());
    };
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("packages/pkg"))?;
    run(&repo, "git", &["init", "-q"])?;
    fs::write(
        repo.join("package.json"),
        r#"{"name":"demo","workspaces":["packages/*"],"dependencies":{"pkg":"workspace:*"}}"#,
    )?;
    fs::write(
        repo.join("packages/pkg/package.json"),
        r#"{"name":"pkg","version":"1.0.0"}"#,
    )?;
    fs::write(repo.join(".gitignore"), "node_modules\n.svelte-kit\n")?;
    run(&repo, "bun", &["install", "--lockfile-only"])?;
    use std::io::Write;
    let mut lockfile = fs::OpenOptions::new()
        .append(true)
        .open(repo.join("bun.lock"))?;
    writeln!(lockfile, "// {}", "large-lock-regression".repeat(600))?;
    drop(lockfile);
    run(&repo, "git", &["add", "."])?;
    run(
        &repo,
        "git",
        &[
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "user.name=Test",
            "commit",
            "-qm",
            "fixture",
        ],
    )?;
    let common = repo.join(".git");
    fs::create_dir(common.join("cowtree"))?;
    fs::write(
        common.join("cowtree/repo.json"),
        r#"{"schema":1,"repo_id":"a3ae748a-583f-4040-a65c-655cf0569673"}"#,
    )?;
    environment::enable(&common, &repo)?;
    use std::os::unix::ffi::OsStringExt;
    let mut paths = (0..19)
        .map(|n| root.join(format!("worktree-{n}")))
        .collect::<Vec<_>>();
    paths.push(root.join(std::ffi::OsString::from_vec(b"worktree-\xff".to_vec())));
    for path in &paths {
        ensure!(
            Command::new("git")
                .current_dir(&repo)
                .args(["worktree", "add", "-q", "--detach"])
                .arg(path)
                .status()?
                .success(),
            "create linked worktree"
        );
    }
    let results = std::thread::scope(|scope| {
        let workers = paths
            .iter()
            .map(|p| scope.spawn(|| environment::prepare(&common, p)))
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Result<Vec<_>>>()
    })?;
    let first = &results[0];
    assert_eq!(results.iter().filter(|r| r.snapshot_hit).count(), 19);
    assert!(results
        .iter()
        .all(|r| r.input_key == first.input_key
            && r.dependency_snapshot == first.dependency_snapshot));
    let a = paths[0].clone();
    let b = paths[1].clone();
    let link = Path::new("node_modules/pkg");
    assert_eq!(fs::canonicalize(a.join(link))?, a.join("packages/pkg"));
    assert_eq!(fs::canonicalize(b.join(link))?, b.join("packages/pkg"));
    let store = common
        .join("cowtree/snapshots/deps")
        .join(first.dependency_snapshot.as_ref().unwrap())
        .join("tree");
    let ino = |p: &Path| -> Result<u64> { Ok(p.symlink_metadata()?.ino()) };
    assert_ne!(ino(&a.join(link))?, ino(&b.join(link))?);
    assert_ne!(ino(&a.join(link))?, ino(&store.join(link))?);
    assert!(environment::outputs_present(&common, &a)?);
    assert!(environment::disposable_roots(&common, &a)?.contains(&PathBuf::from("node_modules")));
    fs::write(a.join("node_modules/private"), "unknown")?;
    assert!(!b.join("node_modules/private").exists());
    assert!(!store.join("node_modules/private").exists());
    assert!(environment::disposable_roots(&common, &a)?.is_empty());
    let mut cmd = Command::new("sh");
    cmd.current_dir(&a).args(["-c","test \"$(command -v bun)\" = \"$COWTREE_BUN_BIN/bun\" && bun --version && bun install --frozen-lockfile"]);
    environment::scope_command(&common, &a, &mut cmd)?;
    assert!(cmd.status()?.success());
    fs::write(
        a.join("package.json"),
        r#"{"name":"demo","workspaces":["packages/*"],"scripts":{"postinstall":"touch UNAUTHORIZED"},"dependencies":{"pkg":"workspace:*"}}"#,
    )?;
    assert!(environment::prepare(&common, &a).is_err());
    assert!(!a.join("UNAUTHORIZED").exists());
    fs::remove_dir_all(b.join("node_modules"))?;
    assert!(!environment::outputs_present(&common, &b)?);
    fs::write(store.join("tamper"), "corrupt")?;
    assert!(environment::prepare(&common, &b).is_err());
    assert!(!b.join("node_modules").exists());
    fs::write(repo.join(".env.local"), "FIXTURE_VALUE=1")?;
    environment::allow_local(&common, &repo, &[PathBuf::from(".env.local")])?;
    environment::prepare(&common, &b)?;
    assert_eq!(fs::read(b.join(".env.local"))?, b"FIXTURE_VALUE=1");
    fs::write(b.join(".env.local"), "user change")?;
    environment::prepare(&common, &b)?;
    assert_eq!(fs::read(b.join(".env.local"))?, b"user change");
    assert!(!environment::disposable_roots(&common, &b)?.contains(&PathBuf::from(".env.local")));
    Ok(())
}

// The stub keeps default tests offline and makes a mid-install failure reproducible.
// Every other subprocess, including Git and cowtree, is the actual executable.
const TEST_BUN: &str = r#"#!/bin/sh
set -eu
case "$1" in
  --no-env-file) echo '{"versions":{"bun":"fixture"},"arch":"fixture","os":"linux","libc":"fixture"}' ;;
  pm) test "$2" = default-trusted ;;
  install)
    mkdir -p node_modules/example
    echo '{"name":"example"}' > node_modules/example/package.json
    echo package-bytes > node_modules/example/index.js
    if test -f patches/example.patch; then cp patches/example.patch node_modules/example/index.js; fi
    echo install >> "$HOME/install-calls"
    if test -f "$HOME/hold-installer"; then
      echo "$$" > "$HOME/installer-pid"
      i=0
      while test -f "$HOME/hold-installer" && test "$i" -lt 200; do
        sleep .05
        i=$((i+1))
      done
    fi
    if test -f "$HOME/fail-install"; then exit 42; fi
    if test -f "$HOME/kit-fixture"; then
      mkdir -p node_modules/@sveltejs/kit node_modules/.bin
      echo '{"name":"@sveltejs/kit","bin":"cli"}' > node_modules/@sveltejs/kit/package.json
      cat > node_modules/@sveltejs/kit/cli <<'KIT'
#!/bin/sh
set -eu
test "$1" = sync
echo sync >> "$HOME/sync-calls"
if test -f needs-matcher; then test -f src/params/count.ts; fi
out=.svelte-kit
if test -f custom-output; then out=custom-kit; fi
mkdir -p "$out"
pwd > "$out/tsconfig.json"
touch "$out/ambient.d.ts"
if test -f app/pages/search/+page.svelte; then
  mkdir -p "$out/types/app/pages/search"
  touch "$out/types/app/pages/search/\$types.d.ts"
fi
KIT
      chmod 755 node_modules/@sveltejs/kit/cli
      ln -sf ../@sveltejs/kit/cli node_modules/.bin/svelte-kit
    fi ;;
  *) exit 2 ;;
esac
"#;

struct BunProject {
    root: PathBuf,
    repo: PathBuf,
}

impl Drop for BunProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl BunProject {
    fn new() -> Result<Self> {
        let root = env::temp_dir().join(format!("cowtree-bun-cli-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let repo = root.join("repo");
        let fixture = Self { root, repo };
        fs::create_dir(&fixture.repo)?;
        let bin = fixture.root.join("bin");
        fs::create_dir(&bin)?;
        fs::write(bin.join("bun"), TEST_BUN)?;
        fs::set_permissions(bin.join("bun"), fs::Permissions::from_mode(0o700))?;
        fixture.git(&["init", "-q"])?;
        fs::write(fixture.repo.join("package.json"), r#"{"name":"fixture"}"#)?;
        fs::write(
            fixture.repo.join("bun.lock"),
            r#"{"workspaces":{"":{}},"packages":{}}"#,
        )?;
        fs::write(
            fixture.repo.join(".gitignore"),
            "node_modules/\n.svelte-kit/\n*.private\n",
        )?;
        fs::write(
            fixture.repo.join(".cowtree.toml"),
            "version = 1\n[workspace]\nbackend = \"git-checkout\"\nreadiness = \"environment\"\n",
        )?;
        Ok(fixture)
    }

    fn command(&self, exe: &str) -> Result<Command> {
        let path = env::var_os("PATH").context("missing PATH")?;
        let mut cmd = Command::new(exe);
        cmd.env_clear()
            .current_dir(&self.repo)
            .env("HOME", &self.root)
            .env(
                "PATH",
                env::join_paths(
                    std::iter::once(self.root.join("bin")).chain(env::split_paths(&path)),
                )?,
            )
            .env("GIT_CONFIG_NOSYSTEM", "1");
        Ok(cmd)
    }

    fn git(&self, args: &[&str]) -> Result<()> {
        let out = self.command("git")?.args(args).output()?;
        ensure!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    fn commit(&self) -> Result<()> {
        self.git(&["add", "."])?;
        self.git(&[
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "user.name=Fixture",
            "commit",
            "-qm",
            "fixture",
        ])
    }

    fn cowtree(&self, args: &[&str]) -> Result<Output> {
        Ok(self
            .command(env!("CARGO_BIN_EXE_cowtree"))?
            .arg("--json")
            .args(args)
            .output()?)
    }

    fn ok(&self, args: &[&str]) -> Result<serde_json::Value> {
        let out = self.cowtree(args)?;
        ensure!(
            out.status.success(),
            "cowtree {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    fn enable(&self) -> Result<()> {
        self.commit()?;
        self.ok(&["enable", "--preset", "bun-sveltekit"])?;
        Ok(())
    }
}

#[test]
fn failed_install_preserves_registration_and_retries_environment_only() -> Result<()> {
    let f = BunProject::new()?;
    f.enable()?;
    let hooks = f.repo.join(".git/hooks");
    let hook = hooks.join("post-checkout");
    fs::write(&hook, "#!/bin/sh\necho checkout >> \"$HOME/hook-calls\"\n")?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))?;
    let fail = f.root.join("fail-install");
    fs::write(&fail, "")?;
    let failed = f.cowtree(&["add", "--ephemeral", "-b", "feature", "../feature"])?;
    assert!(!failed.status.success());
    assert!(failed.stdout.is_empty());
    let err = String::from_utf8_lossy(&failed.stderr);
    assert!(err.contains("CWT_ENVIRONMENT_FAILED"), "{err}");
    let before = f.ok(&["status", "../feature"])?;
    assert_eq!(before[0]["git_readiness"], "ready");
    assert_eq!(before[0]["lifecycle"], "environment_failed");
    assert_eq!(before[0]["ephemeral"], true);
    assert!(f.ok(&["gc"])?["retired"].as_array().unwrap().is_empty());
    let worktree = f.root.join("feature");
    assert!(worktree.join(".git").is_file());
    f.git(&["show-ref", "--verify", "--quiet", "refs/heads/feature"])?;
    let store = f.repo.join(".git/cowtree/snapshots/deps");
    if store.try_exists()? {
        for entry in fs::read_dir(store)? {
            let entry = entry?;
            assert!(
                !entry.file_type()?.is_dir(),
                "left an incomplete snapshot or builder at {:?}",
                entry.path()
            );
        }
    }

    fs::remove_file(fail)?;
    let recovered = f.ok(&["prepare", "../feature"])?;
    assert_eq!(recovered["workspace_id"], before[0]["workspace_id"]);
    assert_eq!(recovered["environment_readiness"], "ready");
    assert_eq!(recovered["ephemeral"], true);
    assert_eq!(
        fs::read(worktree.join("node_modules/example/index.js"))?,
        b"package-bytes\n"
    );
    f.ok(&["prepare", "../feature"])?;
    assert_eq!(fs::read(f.root.join("hook-calls"))?, b"checkout\n");
    assert_eq!(
        fs::read(f.root.join("install-calls"))?,
        b"install\ninstall\n"
    );
    assert_eq!(
        f.ok(&["gc"])?["retired"][0]["workspace_id"],
        recovered["workspace_id"]
    );
    Ok(())
}

#[test]
fn provider_ephemeral_retry_keeps_its_own_allocation_identity() -> Result<()> {
    let f = BunProject::new()?;
    f.enable()?;
    let hold = f.root.join("fail-install");
    fs::write(&hold, "")?;
    let failed = f
        .command(env!("CARGO_BIN_EXE_sg"))?
        .args(["add", "provider", "--ephemeral", "--path", "../wt"])
        .output()?;
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("CWT_ENVIRONMENT_FAILED"));
    let original = f.ok(&["status", "../wt"])?;
    assert_eq!(original[0]["ephemeral"], true);
    fs::remove_file(hold)?;
    let recovered = f.ok(&["prepare", "../wt"])?;
    assert_eq!(recovered["workspace_id"], original[0]["workspace_id"]);
    assert_eq!(
        f.ok(&["gc"])?["retired"][0]["workspace_id"],
        recovered["workspace_id"]
    );

    let replacement = f.ok(&["add", "--git-only", "-b", "replacement", "../wt"])?;
    assert_eq!(replacement["ephemeral"], false);
    assert_ne!(replacement["workspace_id"], recovered["workspace_id"]);
    let old = format!(
        "cowtree:{}:{}",
        recovered["workspace_id"].as_str().unwrap(),
        recovered["generation"]
    );
    let remove = f
        .command(env!("CARGO_BIN_EXE_sg"))?
        .args(["remove", &old])
        .output()?;
    assert!(
        remove.status.success(),
        "{}",
        String::from_utf8_lossy(&remove.stderr)
    );
    assert_eq!(
        f.ok(&["status", "../wt"])?[0]["workspace_id"],
        replacement["workspace_id"]
    );
    Ok(())
}

#[test]
fn local_copy_grant_refuses_tracked_generated_and_linked_sources() -> Result<()> {
    let f = BunProject::new()?;
    f.enable()?;
    let local = f.repo.join("credentials.private");
    fs::write(&local, b"private fixture")?;
    fs::create_dir(f.repo.join("node_modules"))?;
    fs::write(f.repo.join("node_modules/user-data"), b"private output")?;
    symlink(&local, f.repo.join("linked.private"))?;
    for path in [
        "package.json",
        "node_modules/user-data",
        "linked.private",
        ".git/config",
    ] {
        let out = f.cowtree(&["enable", "--preset", "bun-sveltekit", "--copy-local", path])?;
        assert!(!out.status.success(), "{path}");
        assert!(!f.repo.join(".git/cowtree/copy-local.json").exists());
    }
    f.ok(&[
        "enable",
        "--preset",
        "bun-sveltekit",
        "--copy-local",
        "credentials.private",
    ])?;
    f.ok(&["add", "--detach", "../local"])?;
    let copied = f.root.join("local/credentials.private");
    assert_eq!(fs::read(&copied)?, b"private fixture");
    assert_eq!(fs::metadata(&copied)?.mode() & 0o777, 0o600);
    assert_ne!(fs::metadata(&copied)?.ino(), fs::metadata(&local)?.ino());
    fs::write(&copied, b"workspace secret")?;
    let remove = f.cowtree(&["remove", "../local"])?;
    assert!(!remove.status.success());
    assert_eq!(fs::read(&copied)?, b"workspace secret");
    assert_eq!(fs::read(local)?, b"private fixture");
    Ok(())
}

#[test]
fn route_change_reruns_sync_only_when_readiness_is_requested() -> Result<()> {
    let f = BunProject::new()?;
    fs::write(f.root.join("kit-fixture"), "")?;
    fs::write(
        f.repo.join("package.json"),
        r#"{"name":"app","dependencies":{"@sveltejs/kit":"2.0.1"}}"#,
    )?;
    fs::write(
        f.repo.join("bun.lock"),
        r#"{"workspaces":{"":{}},"packages":{"@sveltejs/kit":["@sveltejs/kit@2.0.1","sha512-fixture"]}}"#,
    )?;
    f.enable()?;
    let first = f.ok(&["add", "--detach", "../kit"])?;
    let worktree = f.root.join("kit");
    let sync_calls = f.root.join("sync-calls");
    assert_eq!(fs::read(&sync_calls)?, b"sync\n");
    let generated = worktree.join(".svelte-kit/dev/+generated.svelte");
    fs::create_dir_all(generated.parent().unwrap())?;
    fs::write(&generated, b"ignored dev output")?;
    assert_eq!(
        f.ok(&["status", "../kit"])?[0]["environment_readiness"],
        "ready"
    );
    let routes = worktree.join("app/pages/search");
    fs::create_dir_all(&routes)?;
    fs::write(routes.join("+page.svelte"), "<h1>Search</h1>")?;
    assert_eq!(
        f.ok(&["status", "../kit"])?[0]["environment_readiness"],
        "stale"
    );
    assert_eq!(fs::read(&sync_calls)?, b"sync\n");
    let after = f.ok(&["prepare", "../kit"])?;
    assert_eq!(after["environment_readiness"], "ready");
    assert_ne!(first["input_key"], after["input_key"]);
    assert_eq!(fs::read(&sync_calls)?, b"sync\nsync\n");
    let tsconfig = worktree.join(".svelte-kit/tsconfig.json");
    assert_eq!(
        fs::read_to_string(&tsconfig)?.trim_end(),
        worktree.canonicalize()?.to_str().unwrap()
    );
    let ambient = worktree.join(".svelte-kit/ambient.d.ts");
    fs::remove_file(&ambient)?;
    assert_eq!(
        f.ok(&["status", "../kit"])?[0]["environment_readiness"],
        "stale"
    );
    assert!(!f.cowtree(&["doctor", "--deep"])?.status.success());
    assert!(f
        .cowtree(&[
            "run",
            "../kit",
            "--",
            "test",
            "-f",
            ".svelte-kit/ambient.d.ts"
        ])?
        .status
        .success());
    assert!(ambient.is_file());
    let declarations = worktree.join(".svelte-kit/types/app/pages/search/$types.d.ts");
    fs::remove_file(&declarations)?;
    assert_eq!(
        f.ok(&["status", "../kit"])?[0]["environment_readiness"],
        "stale"
    );
    f.ok(&["prepare", "../kit"])?;
    assert!(declarations.is_file());
    fs::remove_file(&tsconfig)?;
    assert_eq!(
        f.ok(&["status", "../kit"])?[0]["environment_readiness"],
        "stale"
    );
    f.ok(&["prepare", "../kit"])?;
    assert!(tsconfig.is_file());
    Ok(())
}

#[test]
fn patch_bytes_jsonc_and_unrelated_fixture_use_bun_input_semantics() -> Result<()> {
    let f = BunProject::new()?;
    fs::create_dir_all(f.repo.join("tests/fixtures/invalid"))?;
    fs::write(f.repo.join("tests/fixtures/invalid/package.json"), "{oops")?;
    fs::create_dir(f.repo.join("patches"))?;
    fs::write(f.repo.join("patches/example.patch"), b"first")?;
    fs::write(
        f.repo.join("package.json"),
        r#"{
        // This project uses Bun's manifest parser.
        "name":"fixture","dependencies":{"example":"1.2.3"},
        "patchedDependencies":{"example@1.2.3":"patches/example.patch"},
    }"#,
    )?;
    f.enable()?;
    let first = f.ok(&["add", "--detach", "../patch"])?;
    let wt = f.root.join("patch");
    let installed = wt.join("node_modules/example/index.js");
    assert_eq!(fs::read(&installed)?, b"first");
    fs::write(wt.join("patches/example.patch"), b"second")?;
    assert_eq!(
        f.ok(&["status", "../patch"])?[0]["environment_readiness"],
        "stale"
    );
    let second = f.ok(&["prepare", "../patch"])?;
    assert_ne!(first["input_key"], second["input_key"]);
    assert_eq!(fs::read(&installed)?, b"second");
    fs::remove_dir_all(wt.join("node_modules/example"))?;
    assert_eq!(
        f.ok(&["status", "../patch"])?[0]["environment_readiness"],
        "stale"
    );
    assert!(!f.cowtree(&["doctor", "--deep"])?.status.success());
    f.ok(&["prepare", "../patch"])?;
    assert_eq!(fs::read(installed)?, b"second");
    Ok(())
}

#[test]
fn local_grant_change_applies_to_ready_worktree_and_preserves_destination_edits() -> Result<()> {
    let f = BunProject::new()?;
    f.enable()?;
    f.ok(&["add", "--detach", "../work"])?;
    fs::write(f.repo.join("settings.private"), b"local")?;
    f.ok(&[
        "enable",
        "--preset",
        "bun-sveltekit",
        "--copy-local",
        "settings.private",
    ])?;
    assert_eq!(
        f.ok(&["status", "../work"])?[0]["environment_readiness"],
        "stale"
    );
    f.ok(&["prepare", "../work"])?;
    let copy = f.root.join("work/settings.private");
    assert_eq!(fs::read(&copy)?, b"local");
    fs::write(&copy, b"workspace")?;
    f.ok(&["enable", "--preset", "bun-sveltekit"])?;
    f.ok(&["prepare", "../work"])?;
    assert_eq!(fs::read(&copy)?, b"workspace");
    fs::remove_file(&copy)?;
    assert_eq!(
        f.ok(&["status", "../work"])?[0]["environment_readiness"],
        "stale"
    );
    f.ok(&["prepare", "../work"])?;
    assert_eq!(fs::read(&copy)?, b"local");
    fs::remove_file(&copy)?;
    symlink(f.repo.join("settings.private"), &copy)?;
    assert_eq!(
        f.ok(&["status", "../work"])?[0]["environment_readiness"],
        "stale"
    );
    assert!(!f.cowtree(&["prepare", "../work"])?.status.success());
    assert!(copy.symlink_metadata()?.is_symlink());
    Ok(())
}

#[test]
fn local_resolver_config_is_authorized_before_copy_and_survives_relocation() -> Result<()> {
    let mut f = BunProject::new()?;
    f.commit()?;
    let original = b"save-exact=true\n";
    fs::write(f.repo.join(".npmrc"), original)?;
    f.ok(&[
        "enable",
        "--preset",
        "bun-sveltekit",
        "--copy-local",
        ".npmrc",
    ])?;
    f.git(&["worktree", "add", "--detach", "../native"])?;
    let linked = f.root.join("native");
    let enable_in_linked = || -> Result<Output> {
        Ok(f.command(env!("CARGO_BIN_EXE_cowtree"))?
            .current_dir(&linked)
            .args(["enable", "--preset", "bun-sveltekit"])
            .output()?)
    };
    assert!(enable_in_linked()?.status.success());
    assert!(!linked.join(".npmrc").exists());
    let saved = fs::read(f.repo.join(".git/cowtree/bun-policy.json"))?;
    fs::write(linked.join(".npmrc"), b"fund=false")?;
    assert!(!enable_in_linked()?.status.success());
    assert_eq!(
        fs::read(f.repo.join(".git/cowtree/bun-policy.json"))?,
        saved
    );
    f.ok(&["add", "--detach", "../initial"])?;
    let wt = f.root.join("initial");
    assert_eq!(fs::read(wt.join(".npmrc"))?, original);
    fs::write(wt.join(".npmrc"), b"changed=true")?;
    assert!(!f.cowtree(&["prepare", "../initial"])?.status.success());
    assert_eq!(fs::read(wt.join(".npmrc"))?, b"changed=true");
    f.ok(&["eject", "../initial"])?;
    f.git(&["worktree", "remove", "--force", "../initial"])?;

    // A pre-identity grant in the old schema remains usable in place.
    let policy_file = f.repo.join(".git/cowtree/bun-policy.json");
    let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(&policy_file)?)?;
    legacy["copy_local"]
        .as_object_mut()
        .unwrap()
        .remove("source_id");
    fs::write(&policy_file, serde_json::to_vec(&legacy)?)?;
    f.ok(&["add", "--detach", "../legacy"])?;
    assert_eq!(fs::read(f.root.join("legacy/.npmrc"))?, original);
    f.ok(&["eject", "../legacy"])?;
    f.git(&["worktree", "remove", "--force", "../legacy"])?;
    f.ok(&["enable", "--preset", "bun-sveltekit"])?;
    let renamed = f.root.join("renamed-primary");
    fs::rename(&f.repo, &renamed)?;
    f.repo = renamed;
    f.ok(&["enable", "--preset", "bun-sveltekit"])?;
    f.ok(&["add", "--detach", "../next"])?;
    let next = f.root.join("next");
    assert_eq!(fs::read(next.join(".npmrc"))?, original);
    fs::remove_file(next.join(".npmrc"))?;
    fs::write(
        next.join("package.json"),
        r#"{"name":"fixture","scripts":{"postinstall":"touch UNAPPROVED"}}"#,
    )?;
    assert!(!f.cowtree(&["prepare", "../next"])?.status.success());
    assert!(!next.join(".npmrc").exists());
    assert!(!next.join("UNAPPROVED").exists());
    Ok(())
}

#[test]
fn a_reused_linked_checkout_cannot_supply_files_for_an_old_grant() -> Result<()> {
    let f = BunProject::new()?;
    f.commit()?;
    f.git(&["worktree", "add", "--detach", "../linked"])?;
    let source = f.root.join("linked");
    fs::write(source.join("source.private"), b"first")?;
    let grant = f
        .command(env!("CARGO_BIN_EXE_cowtree"))?
        .current_dir(&source)
        .args([
            "enable",
            "--preset",
            "bun-sveltekit",
            "--copy-local",
            "source.private",
        ])
        .output()?;
    assert!(grant.status.success(), "{grant:?}");
    f.ok(&["add", "--detach", "../first"])?;
    assert_eq!(fs::read(f.root.join("first/source.private"))?, b"first");
    f.git(&["worktree", "remove", "--force", "../linked"])?;
    f.git(&["worktree", "add", "--detach", "../linked"])?;
    fs::write(source.join("source.private"), b"second")?;
    let result = f.cowtree(&["add", "--detach", "../second"])?;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("different worktree"));
    assert!(!f.root.join("second/source.private").exists());
    Ok(())
}

#[test]
fn matcher_deletion_invalidates_custom_kit_output() -> Result<()> {
    let f = BunProject::new()?;
    fs::write(f.root.join("kit-fixture"), "")?;
    fs::write(
        f.repo.join("package.json"),
        r#"{"name":"app","dependencies":{"@sveltejs/kit":"2.0.1"}}"#,
    )?;
    fs::write(
        f.repo.join("bun.lock"),
        r#"{"workspaces":{"":{}},"packages":{"@sveltejs/kit":["@sveltejs/kit@2.0.1","sha512-fixture"]}}"#,
    )?;
    fs::create_dir_all(f.repo.join("src/params"))?;
    fs::write(
        f.repo.join("src/params/count.ts"),
        "export const match = () => true;",
    )?;
    fs::write(f.repo.join("needs-matcher"), "")?;
    fs::write(f.repo.join("custom-output"), "")?;
    fs::write(
        f.repo.join("tsconfig.json"),
        r#"{"extends":"./custom-kit/tsconfig.json"}"#,
    )?;
    f.enable()?;
    f.ok(&["add", "--detach", "../kit"])?;
    let wt = f.root.join("kit");
    assert!(wt.join("custom-kit/tsconfig.json").is_file());
    assert!(!wt.join(".svelte-kit").exists());
    fs::remove_file(wt.join("custom-kit/tsconfig.json"))?;
    assert_eq!(
        f.ok(&["status", "../kit"])?[0]["environment_readiness"],
        "stale"
    );
    f.ok(&["prepare", "../kit"])?;
    fs::remove_file(wt.join("src/params/count.ts"))?;
    assert_eq!(
        f.ok(&["status", "../kit"])?[0]["environment_readiness"],
        "stale"
    );
    assert!(!f.cowtree(&["prepare", "../kit"])?.status.success());
    Ok(())
}

#[test]
fn checksum_failure_inside_existing_dependency_tree_reaches_deep_doctor() -> Result<()> {
    let f = BunProject::new()?;
    f.enable()?;
    f.ok(&["add", "--detach", "../work"])?;
    f.ok(&["doctor", "--deep"])?;
    fs::write(f.root.join("work/node_modules/example/index.js"), b"edited")?;
    let failed = f.cowtree(&["doctor", "--deep"])?;
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("environment output changed"));
    Ok(())
}

#[test]
fn failed_copy_grant_leaves_an_unenabled_repo_and_native_shim() -> Result<()> {
    let f = BunProject::new()?;
    f.commit()?;
    let shim = f.root.join("shim");
    f.ok(&["setup", "--shim-dir", shim.to_str().unwrap()])?;
    assert!(!f
        .cowtree(&[
            "enable",
            "--preset",
            "bun-sveltekit",
            "--copy-local",
            "package.json"
        ])?
        .status
        .success());
    let store = f.repo.join(".git/cowtree");
    assert!(!store.join("enabled").exists() && !store.join("bun-policy.json").exists());
    let child = f
        .command(shim.join("git").to_str().unwrap())?
        .args(["worktree", "add", "--detach", "../native"])
        .output()?;
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(!f.root.join("install-calls").exists());
    assert_eq!(f.ok(&["status"])?, serde_json::json!([]));
    Ok(())
}

#[test]
fn surviving_installer_retains_workspace_and_builder_until_it_exits() -> Result<()> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let f = BunProject::new()?;
    f.enable()?;
    let hold = f.root.join("hold-installer");
    fs::write(&hold, "")?;
    let mut parent = f
        .command(env!("CARGO_BIN_EXE_cowtree"))?
        .args(["add", "--detach", "../held"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let until = Instant::now() + Duration::from_secs(10);
    while !f.root.join("installer-pid").exists() {
        ensure!(Instant::now() < until, "installer did not reach barrier");
        std::thread::sleep(Duration::from_millis(20));
    }
    parent.kill()?;
    parent.wait()?;
    let failed = f.cowtree(&["prepare", "../held"])?;
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("CWT_WORKSPACE_BUSY"));
    assert_eq!(fs::read(f.root.join("install-calls"))?, b"install\n");
    let dir = f.repo.join(".git/cowtree/snapshots/deps");
    let builder = fs::read_dir(&dir)?
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_string_lossy().starts_with(".builder-"))
        .context("missing builder")?
        .path();
    let foreign = dir.join(".builder-unrecognized");
    fs::create_dir(&foreign)?;
    fs::write(foreign.join("data"), b"preserve")?;
    f.ok(&["gc"])?;
    assert!(builder.exists());
    fs::remove_file(&hold)?;
    let until = Instant::now() + Duration::from_secs(10);
    while builder.exists() {
        ensure!(
            Instant::now() < until,
            "completed orphaned builder was not reclaimed"
        );
        f.ok(&["gc"])?;
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fs::read(foreign.join("data"))?, b"preserve");
    f.ok(&["prepare", "../held"])?;
    Ok(())
}

#[test]
fn success_from_installer_without_a_required_package_cannot_publish_ready() -> Result<()> {
    for (group, optional) in [
        ("dependencies", false),
        ("devDependencies", false),
        ("optionalDependencies", true),
    ] {
        let f = BunProject::new()?;
        fs::write(
            f.repo.join("package.json"),
            serde_json::to_vec(&serde_json::json!({
                "name": "fixture", group: {"absent": "1.0.0"}
            }))?,
        )?;
        f.enable()?;
        let result = f.cowtree(&["add", "--detach", "../work"])?;
        assert_eq!(
            result.status.success(),
            optional,
            "{group}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        if !optional {
            assert!(
                String::from_utf8_lossy(&result.stderr).contains("required Bun dependency absent")
            );
            assert_eq!(
                f.ok(&["status", "../work"])?[0]["lifecycle"],
                "environment_failed"
            );
        }
    }
    Ok(())
}

#[test]
fn deep_check_of_a_preexisting_dependency_root_keeps_its_user_data_private() -> Result<()> {
    let f = BunProject::new()?;
    fs::write(
        f.repo.join("package.json"),
        r#"{"name":"app","dependencies":{"example":"1.0.0"}}"#,
    )?;
    f.enable()?;
    let hook = f.repo.join(".git/hooks/post-checkout");
    fs::write(
        &hook,
        "#!/bin/sh\nmkdir -p node_modules\necho mine > node_modules/user-notes\n",
    )?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))?;
    f.ok(&["add", "--detach", "../work"])?;
    let wt = f.root.join("work");
    f.ok(&["doctor", "--deep"])?;
    fs::remove_file(wt.join("node_modules/example/index.js"))?;
    let bad = f.cowtree(&["doctor", "--deep"])?;
    assert!(
        !bad.status.success()
            && String::from_utf8_lossy(&bad.stderr).contains("environment output changed")
    );
    assert!(!f.cowtree(&["remove", "../work"])?.status.success());
    assert_eq!(fs::read(wt.join("node_modules/user-notes"))?, b"mine\n");
    Ok(())
}
