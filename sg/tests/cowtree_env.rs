//! A real frozen Bun workspace graph, prepared in independent Git worktrees.
//! Run the opt-in integration with `cargo test --test cowtree_env -- --ignored`.
use anyhow::{ensure, Context, Result};
use simgit_cli::environment;
use std::{
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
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
