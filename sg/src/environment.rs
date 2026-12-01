//! Locally authorized Bun/SvelteKit preparation. Snapshot builders see only
//! package manifests and a frozen lock. Project hooks run in the destination.
mod inputs;
mod tree;

use anyhow::{bail, ensure, Context, Result};
use inputs::{load, Inputs};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use uuid::Uuid;

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredPath(#[serde(with = "crate::journal::path")] PathBuf);

const ADAPTER: &str = "bun-sveltekit-1";
const INSTALL: &[&str] = &["install", "--frozen-lockfile", "--backend", "copyfile"];

#[derive(Debug)]
pub struct EnvironmentReport {
    pub input_key: String,
    pub dependency_snapshot: Option<String>,
    pub snapshot_hit: bool,
}

fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    Ok(())
}

struct Temporary(PathBuf);
impl Temporary {
    fn create(parent: &Path) -> Result<Self> {
        let path = parent.join(format!(".builder-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    let parent = path.parent().context("missing state parent")?;
    private_dir(parent)?;
    let stage = Temporary::create(parent)?;
    let tmp = stage.0.join("metadata");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.sync_all()?;
    fs::rename(tmp, path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn policy(common: &Path) -> PathBuf {
    common.join("cowtree/bun-policy.json")
}

pub fn enabled(common_dir: &Path) -> bool {
    policy(common_dir).is_file()
}

pub fn enable(common_dir: &Path, project: &Path) -> Result<()> {
    let input = load(common_dir, project)?;
    eprintln!("Bun/SvelteKit preparation permits bun install --frozen-lockfile --backend copyfile and each project's installed svelte-kit sync.");
    for (name, script) in &input.scripts {
        eprintln!("  {name}: {script}");
    }
    write_json(
        &policy(common_dir),
        &json!({
            "schema": 1, "adapter": ADAPTER, "authorization": input.authorization,
            "bun": StoredPath(input.bun), "lock_digest":input.lock_digest, "snapshot_policy": "validated"
        }),
    )
}

fn authorized(common: &Path, project: &Path) -> Result<Inputs> {
    let input = load(common, project)?;
    let saved: Value = serde_json::from_slice(
        &fs::read(policy(common)).context("enable the bun-sveltekit preset first")?,
    )?;
    let saved_bun: StoredPath = serde_json::from_value(saved["bun"].clone())?;
    ensure!(saved["schema"] == 1 && saved["adapter"] == ADAPTER
        && saved["authorization"] == input.authorization && saved_bun.0 == input.bun,
        "Bun executable or authorized install inputs changed; review and run cowtree enable --preset bun-sveltekit");
    Ok(input)
}

pub fn current_key(common_dir: &Path, project: &Path) -> Result<String> {
    let input = authorized(common_dir, project)?;
    // Arbitrary lifecycle scripts may read inputs outside the project.
    // Re-run the locally authorized private preparation on the next launch.
    Ok(if input.unknown_script_inputs {
        Uuid::new_v4().to_string()
    } else {
        input.readiness_key
    })
}

fn run(mut command: Command, name: &str) -> Result<()> {
    // Hooks and installs must not contaminate a parent's porcelain/JSON stdout.
    let status = command
        .stdout(Stdio::from(std::io::stderr()))
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("run {name}"))?;
    ensure!(status.success(), "{name} failed ({status})");
    Ok(())
}

// Hold a cross-repository permit only during the Bun installer process.
// Crashes release OS file locks. Never hold a repository-wide mutex here.
fn install(command: Command, name: &str) -> Result<()> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/state")))
        .context("cannot locate user state for Bun install permits")?
        .join("cowtree/install-slots");
    let permits = [
        crate::journal::lock(&state.join("0"))?,
        crate::journal::lock(&state.join("1"))?,
    ];
    let start = std::time::Instant::now();
    loop {
        for permit in &permits {
            match permit.try_lock() {
                Ok(()) => return run(command, name),
                Err(std::fs::TryLockError::WouldBlock) => (),
                Err(std::fs::TryLockError::Error(err)) => return Err(err.into()),
            }
        }
        ensure!(
            start.elapsed() < std::time::Duration::from_secs(300),
            "CWT_WORKSPACE_BUSY waiting for Bun installations"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn receipt(common: &Path, project: &Path) -> Result<PathBuf> {
    let out = crate::git_runner::command(project)?
        .args(["rev-parse", "--path-format=absolute", "--git-dir"])
        .output()?;
    ensure!(out.status.success(), "cannot resolve worktree metadata");
    use std::os::unix::ffi::OsStrExt;
    let raw = out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout);
    let admin = Path::new(std::ffi::OsStr::from_bytes(raw)).canonicalize()?;
    let common = common.canonicalize()?;
    ensure!(
        admin == common || admin.parent() == Some(&common.join("worktrees")),
        "unexpected Git administrative directory"
    );
    Ok(admin.join("cowtree-environment.json"))
}

fn read_receipt(path: &Path) -> Result<Value> {
    match fs::read(path) {
        Ok(data) => {
            let v: Value = serde_json::from_slice(&data)?;
            ensure!(
                v["schema"] == 1 && v["roots"].is_object(),
                "unknown environment receipt at {}",
                path.display()
            );
            Ok(v)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(json!({"schema":1,"roots":{}})),
        Err(e) => Err(e.into()),
    }
}

/// Verify the complete type, mode, link target and file bytes under each
/// originally absent output before it can be classified as disposable.
pub fn disposable_roots(common_dir: &Path, project: &Path) -> Result<Vec<PathBuf>> {
    let saved = read_receipt(&receipt(common_dir, project)?)?;
    let mut roots = Vec::new();
    for (key, expected) in saved["roots"].as_object().unwrap() {
        let rel = tree::relative(Path::new(key))?;
        tree::real_parents(project, rel)?;
        if matches!(
            rel.file_name().and_then(|s| s.to_str()),
            Some("node_modules" | ".svelte-kit")
        ) && tree::digest(&project.join(rel)).ok().as_deref() == expected.as_str()
            && expected.is_string()
        {
            roots.push(rel.to_owned());
        }
    }
    Ok(roots)
}

fn prepare_snapshot(
    common: &Path,
    project: &Path,
    input: &Inputs,
    approved_lock: bool,
) -> Result<Option<bool>> {
    let store = common.join("cowtree/snapshots/deps");
    private_dir(&store)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(store.join(format!("{}.lock", input.key)))?;
    lock.lock()?;
    let snapshot = store.join(&input.key);
    let hit = snapshot.try_exists()?;
    if !hit {
        let stage = Temporary::create(&store)?;
        let builder = stage.0.join("project");
        private_dir(&builder)?;
        for (rel, bytes) in &input.files {
            let dest = builder.join(rel);
            private_dir(dest.parent().unwrap())?;
            fs::write(dest, bytes)?;
        }
        let mut command = input.install(&builder);
        command.arg("--ignore-scripts");
        install(command, "frozen snapshot install")?;
        if !tree::portable(&builder, input, approved_lock)? {
            eprintln!(
                "cowtree: dependency lifecycle or native module requires workspace-local install"
            );
            return Ok(None);
        }
        let publish = stage.0.join("publish");
        let tree = publish.join("tree");
        private_dir(&tree)?;
        for rel in &input.modules {
            if builder.join(rel).try_exists()? {
                tree::copy_checked(&builder, &tree, rel, true)?;
            }
        }
        // Seal only independently copied files with relative, contained links.
        let digest = tree::digest(&tree)?;
        let mut roots = serde_json::Map::new();
        for rel in &input.modules {
            if tree.join(rel).try_exists()? {
                roots.insert(
                    rel.to_str().context("invalid workspace name")?.to_owned(),
                    json!(tree::digest(&tree.join(rel))?),
                );
            }
        }
        let signature = tree::signature(&tree)?;
        write_json(
            &publish.join("seal.json"),
            &json!({"schema":1, "key":input.key, "digest":digest,"signature":signature,"roots":roots}),
        )?;
        write_json(&publish.join("cowtree-copy-only-v1"), &json!({"schema":1}))?;
        tree::sync_directories(&tree)?;
        fs::rename(publish, &snapshot)?;
        File::open(&store)?.sync_all()?;
    }
    check_seal(&snapshot, &input.key)?;
    let source = snapshot.join("tree");
    for rel in &input.modules {
        if source.join(rel).try_exists()? {
            tree::real_parents(project, rel)?;
            ensure!(
                project
                    .join(rel)
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == ErrorKind::NotFound),
                "dependency destination already exists at {}",
                project.join(rel).display()
            );
            let parent = project.join(rel).parent().unwrap().to_owned();
            let stage = Temporary::create(&parent)?;
            tree::copy_tree(&source.join(rel), &stage.0.join("installed"), false)?;
            fs::rename(stage.0.join("installed"), project.join(rel))?;
        }
    }
    Ok(Some(hit))
}

pub fn prepare(common_dir: &Path, project: &Path) -> Result<EnvironmentReport> {
    let receipt = receipt(common_dir, project)?;
    let lease = crate::journal::lock(&receipt.with_extension("lock"))?;
    lease
        .try_lock()
        .context("CWT_WORKSPACE_BUSY environment preparation")?;
    let mut input = authorized(common_dir, project)?;
    if common_dir.join("cowtree/copy-local.json").try_exists()? {
        copy_local(common_dir, project)?;
        input = authorized(common_dir, project)?;
    }
    let previous = read_receipt(&receipt)?;
    let outputs: Vec<_> = input
        .modules
        .iter()
        .cloned()
        .chain(input.kits.iter().map(|p| p.join(".svelte-kit")))
        .collect();
    let mut owned = Vec::new();
    let mut fresh_modules = true;
    for rel in &outputs {
        tree::real_parents(project, rel)?;
        match project.join(rel).symlink_metadata() {
            Ok(meta) => {
                ensure!(
                    meta.is_dir(),
                    "unexpected symlink or file at {}",
                    project.join(rel).display()
                );
                if rel.ends_with("node_modules") {
                    fresh_modules = false;
                }
                let expected = &previous["roots"][rel.to_str().context("non-UTF8 output path")?];
                if expected.is_string() && expected == &tree::digest(&project.join(rel))? {
                    owned.push(rel);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                owned.push(rel);
            }
            Err(e) => return Err(e.into()),
        }
    }
    let mut snapshot = None;
    let mut hit = false;
    let policy: Value = serde_json::from_slice(&fs::read(policy(common_dir))?)?;
    let approved_lock = policy["lock_digest"] == input.lock_digest;
    let mounted = if !receipt.try_exists()? {
        mounted_snapshot(common_dir, &receipt, &input, project)?
    } else {
        None
    };
    if let Some(ref verified) = mounted {
        hit = true;
        snapshot = Some(input.key.clone());
        for rel in verified {
            owned.push(rel);
        }
    } else if input.reusable && fresh_modules {
        if let Some(warm) = prepare_snapshot(common_dir, project, &input, approved_lock)? {
            hit = warm;
            snapshot = Some(input.key.clone());
        }
    }
    if snapshot.is_none() {
        if let Some(reason) = &input.private_reason {
            eprintln!("cowtree: workspace-local Bun install ({reason})");
        }
        ensure!(approved_lock, "new lockfile may execute changed installation scripts; review cowtree enable --preset bun-sveltekit");
        let mut command = input.install(project);
        command
            .arg("--cache-dir")
            .arg(receipt.parent().unwrap().join("cowtree-bun-cache"));
        install(command, "workspace-local frozen install")?;
    }
    for kit in &input.kits {
        let cwd = project.join(kit);
        let local = cwd.join("node_modules/.bin/svelte-kit");
        let exe = if local.try_exists()? {
            local
        } else {
            project.join("node_modules/.bin/svelte-kit")
        };
        let exe = exe
            .canonicalize()
            .context("locate the installed svelte-kit executable")?;
        ensure!(
            exe.starts_with(project.canonicalize()?),
            "svelte-kit executable escapes workspace"
        );
        let kit_root = [
            cwd.join("node_modules/@sveltejs/kit"),
            project.join("node_modules/@sveltejs/kit"),
        ]
        .into_iter()
        .find(|root| root.join("package.json").is_file())
        .context("installed @sveltejs/kit is missing")?;
        let package: Value = serde_json::from_slice(&fs::read(kit_root.join("package.json"))?)?;
        let declared = package["bin"]["svelte-kit"]
            .as_str()
            .or_else(|| package["bin"].as_str())
            .context("missing @sveltejs/kit executable declaration")?;
        ensure!(
            package["name"] == "@sveltejs/kit" && kit_root.join(declared).canonicalize()? == exe,
            "svelte-kit command is shadowed by another package"
        );
        let mut command = Command::new(exe);
        command.current_dir(&cwd).arg("sync");
        run(command, "svelte-kit sync")?;
        ensure!(
            cwd.join(".svelte-kit/tsconfig.json").is_file(),
            "svelte-kit sync did not generate tsconfig.json in {}",
            cwd.display()
        );
    }
    let after = authorized(common_dir, project)?;
    if input.readiness_key != after.readiness_key {
        bail!(
            "installation inputs changed while preparing {}; retry cowtree prepare",
            project.display()
        );
    }
    let sealed = if let Some(ref key) = snapshot {
        serde_json::from_slice(&fs::read(
            checked_snapshot(common_dir, key)?.join("seal.json"),
        )?)?
    } else {
        Value::Null
    };
    let mut roots = serde_json::Map::new();
    for rel in owned {
        if project.join(rel).try_exists()? {
            roots.insert(
                rel.to_str().context("non-UTF8 output path")?.to_owned(),
                match sealed["roots"][rel.to_str().unwrap()].as_str() {
                    Some(digest) => json!(digest),
                    None => json!(tree::digest(&project.join(rel))?),
                },
            );
        }
    }
    let required = outputs
        .iter()
        .filter(|rel| project.join(rel).exists())
        .cloned()
        .chain(
            input
                .kits
                .iter()
                .map(|dir| dir.join(".svelte-kit/tsconfig.json")),
        )
        .collect::<Vec<_>>();
    write_json(
        &receipt,
        &json!({"schema":1, "key":input.readiness_key, "roots":roots,"required":required}),
    )?;
    Ok(EnvironmentReport {
        input_key: input.readiness_key,
        dependency_snapshot: snapshot,
        snapshot_hit: hit,
    })
}

pub(crate) fn tree_digest(path: &Path) -> Result<String> {
    tree::digest(path)
}

/// Cheap readiness gate. Only explicit cleanup and deep verification rehash
/// an entire node_modules tree.
pub fn outputs_present(common: &Path, project: &Path) -> Result<bool> {
    let saved = read_receipt(&receipt(common, project)?)?;
    let Some(required) = saved["required"].as_array() else {
        return Ok(false);
    };
    for value in required {
        let rel = tree::relative(Path::new(value.as_str().context("invalid output receipt")?))?;
        tree::real_parents(project, rel)?;
        if !project.join(rel).try_exists()? {
            return Ok(false);
        }
    }
    Ok(true)
}

const WRAPPER: &str = r#"#!/bin/sh
case "${1-}" in
  install|i|add|a|update|remove|rm|uninstall)
    verb=$1
    shift
    for option in "$@"; do
      case "$option" in
        --backend|--backend=*|--cache-dir|--cache-dir=*)
          echo "cowtree sets the Bun install backend and workspace cache" >&2
          exit 2 ;;
        --) break ;;
      esac
    done
    exec "$COWTREE_REAL_BUN" "$verb" --backend copyfile --cache-dir "$COWTREE_BUN_CACHE" "$@"
    ;;
  *) exec "$COWTREE_REAL_BUN" "$@" ;;
esac
"#;

/// Provide a package-manager wrapper only to the launched command and its
/// descendants. Its cache belongs to the linked worktree's Git admin directory.
pub fn scope_command(common: &Path, project: &Path, cmd: &mut Command) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let saved: Value = serde_json::from_slice(&fs::read(policy(common))?)?;
    let StoredPath(bun) = serde_json::from_value(saved["bun"].clone())?;
    ensure!(
        bun.is_absolute() && bun.is_file(),
        "authorized Bun executable is unavailable"
    );
    let admin = receipt(common, project)?
        .parent()
        .context("invalid environment metadata")?
        .to_owned();
    let bin = admin.join("cowtree-bin");
    let cache = admin.join("cowtree-bun-cache");
    private_dir(&bin)?;
    private_dir(&cache)?;
    let shim = bin.join("bun");
    if fs::read(&shim).ok().as_deref() != Some(WRAPPER.as_bytes()) {
        let stage = Temporary::create(&bin)?;
        let tmp = stage.0.join("bun");
        fs::write(&tmp, WRAPPER)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700))?;
        fs::rename(tmp, shim)?;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let paths =
        std::iter::once(bin.clone()).chain(std::env::split_paths(&path).filter(|p| p != &bin));
    cmd.env("PATH", std::env::join_paths(paths)?)
        .env("COWTREE_REAL_BUN", bun)
        .env("COWTREE_BUN_CACHE", cache)
        .env("COWTREE_BUN_BIN", bin);
    Ok(())
}

fn untracked(project: &Path, rel: &Path) -> Result<()> {
    let out = crate::git_runner::command(project)?
        .args(["--literal-pathspecs", "ls-files", "-z", "--"])
        .arg(rel)
        .output()?;
    ensure!(
        out.status.success() && out.stdout.is_empty(),
        "allowlisted path is tracked or unavailable: {}",
        rel.display()
    );
    Ok(())
}

/// Replace the private allowlist only when explicitly requested by the user.
/// The repository cannot request a source path, an external symlink or a glob.
pub fn allow_local(common: &Path, project: &Path, paths: &[PathBuf]) -> Result<()> {
    let source = project.canonicalize()?;
    receipt(common, &source)?;
    for path in paths {
        tree::real_parents(&source, path)?;
        ensure!(
            path.components()
                .all(|c| c.as_os_str() != "node_modules" && c.as_os_str() != ".svelte-kit"),
            "allowlist cannot overlap generated outputs"
        );
        ensure!(
            source.join(path).symlink_metadata()?.is_file(),
            "allowlist requires a regular local file: {}",
            path.display()
        );
        untracked(&source, path)?;
    }
    let paths = paths.iter().cloned().map(StoredPath).collect::<Vec<_>>();
    write_json(
        &common.join("cowtree/copy-local.json"),
        &json!({"schema":1,"source":StoredPath(source),"paths":paths}),
    )
}

fn copy_local(common: &Path, project: &Path) -> Result<()> {
    let path = common.join("cowtree/copy-local.json");
    if !path.try_exists()? {
        return Ok(());
    }
    let cfg: Value = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(cfg["schema"] == 1, "unknown local allowlist schema");
    let StoredPath(source) = serde_json::from_value(cfg["source"].clone())?;
    let source = source.as_path();
    receipt(common, source)?;
    let paths: Vec<StoredPath> = serde_json::from_value(cfg["paths"].clone())?;
    for StoredPath(rel) in paths {
        let rel = tree::relative(&rel)?;
        tree::real_parents(source, rel)?;
        tree::real_parents(project, rel)?;
        untracked(source, rel)?;
        untracked(project, rel)?;
        let target = project.join(rel);
        match target.symlink_metadata() {
            Ok(meta) => {
                ensure!(
                    meta.is_file(),
                    "non-regular allowlist destination {}",
                    target.display()
                );
                continue;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let local = source.join(rel);
        ensure!(
            local.symlink_metadata()?.is_file(),
            "non-regular allowlist source {}",
            local.display()
        );
        let dir = target.parent().unwrap();
        let stage = Temporary::create(dir)?;
        let tmp = stage.0.join("local");
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        std::io::copy(&mut File::open(local)?, &mut f)?;
        f.sync_all()?;
        // Install without replacing a file an editor created in the meantime.
        fs::hard_link(&tmp, &target)?;
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

fn checked_snapshot(common: &Path, key: &str) -> Result<PathBuf> {
    ensure!(
        key.len() == 64
            && key
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid dependency snapshot key"
    );
    Ok(common.join("cowtree/snapshots/deps").join(key))
}

fn check_seal(snapshot: &Path, key: &str) -> Result<()> {
    let seal: Value = serde_json::from_slice(&fs::read(snapshot.join("seal.json"))?)?;
    let tree = snapshot.join("tree");
    ensure!(
        seal["schema"] == 1
            && seal["key"] == key
            && match seal["signature"].as_str() {
                Some(sig) => sig == tree::signature(&tree)?,
                None => seal["digest"] == tree::digest(&tree)?,
            },
        "dependency snapshot seal mismatch at {}",
        snapshot.display()
    );
    Ok(())
}

/// Before mounting, take a durable pin only on an existing sealed snapshot
/// whose observed source inputs match the registered commit. A checkout hook
/// can still change those inputs; destination preparation verifies them again.
pub(crate) fn pin_lower(
    common: &Path,
    origin: &Path,
    head: &str,
    id: &str,
) -> Result<Option<(String, PathBuf)>> {
    crate::journal::checked_uuid(id)?;
    if !enabled(common) || common.join("cowtree/copy-local.json").try_exists()? {
        return Ok(None);
    }
    let rev = crate::git_runner::command(origin)?
        .args(["rev-parse", "--verify", "HEAD"])
        .output()?;
    let status = crate::git_runner::command(origin)?
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .output()?;
    if !rev.status.success()
        || rev.stdout.strip_suffix(b"\n") != Some(head.as_bytes())
        || !status.status.success()
        || !status.stdout.is_empty()
    {
        return Ok(None);
    }
    let root = crate::git_runner::command(origin)?
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    if !root.status.success() {
        return Ok(None);
    }
    use std::os::unix::ffi::OsStrExt;
    let top = Path::new(std::ffi::OsStr::from_bytes(
        root.stdout.strip_suffix(b"\n").unwrap_or(&root.stdout),
    ));
    let Ok(input) = authorized(common, top) else {
        return Ok(None);
    };
    if !input.reusable {
        return Ok(None);
    }
    let snapshot = checked_snapshot(common, &input.key)?;
    if !snapshot.try_exists()? {
        return Ok(None);
    }
    let lock = crate::journal::lock(&snapshot.with_extension("lock"))?;
    lock.lock()?;
    if !snapshot.try_exists()? {
        return Ok(None);
    }
    check_seal(&snapshot, &input.key)?;
    let pin = snapshot.join("pins").join(id);
    crate::journal::write(&pin, id.as_bytes())?;
    File::open(&snapshot)?.sync_all()?;
    Ok(Some((input.key, snapshot.join("tree"))))
}

pub(crate) fn release_lower(common: &Path, key: &str, id: &str) -> Result<()> {
    crate::journal::checked_uuid(id)?;
    let snapshot = checked_snapshot(common, key)?;
    let lock = crate::journal::lock(&snapshot.with_extension("lock"))?;
    lock.lock()?;
    let pin = snapshot.join("pins").join(id);
    if pin.try_exists()? {
        ensure!(
            fs::read(&pin)? == id.as_bytes(),
            "unexpected dependency pin owner"
        );
        fs::remove_file(&pin)?;
        File::open(pin.parent().unwrap())?.sync_all()?;
    }
    Ok(())
}

fn mounted_snapshot(
    common: &Path,
    receipt: &Path,
    input: &Inputs,
    project: &Path,
) -> Result<Option<Vec<PathBuf>>> {
    let admin = receipt.parent().unwrap();
    let marker = admin.join("cowtree-dependency-lower");
    if !marker.try_exists()? {
        return Ok(None);
    }
    let key = fs::read_to_string(marker)?;
    if key != input.key {
        return Ok(None);
    }
    let id = fs::read_to_string(admin.join("cowtree-id"))?;
    crate::journal::checked_uuid(&id)?;
    let snapshot = checked_snapshot(common, &key)?;
    ensure!(
        fs::read(snapshot.join("pins").join(&id))? == id.as_bytes(),
        "missing workspace dependency pin"
    );
    check_seal(&snapshot, &key)?;
    let seal: Value = serde_json::from_slice(&fs::read(snapshot.join("seal.json"))?)?;
    crate::commands::worktree::repair_registered(common, project)?;
    let upper = crate::commands::worktree::registered_upper(common, project)?;
    let upper_entries = fs::read_dir(upper)?
        .map(|e| Ok(e?.file_name()))
        .collect::<std::io::Result<std::collections::BTreeSet<_>>>()?;
    let mut verified = Vec::new();
    for rel in &input.modules {
        let lower = snapshot.join("tree").join(rel);
        if lower.try_exists()? {
            let first = rel.iter().next().context("empty dependency path")?;
            let mut whiteout = std::ffi::OsString::from(".wh.");
            whiteout.push(first);
            ensure!(
                project.join(rel).symlink_metadata()?.is_dir(),
                "mounted dependency root unavailable"
            );
            if upper_entries.contains(first)
                || upper_entries.contains(&whiteout)
                || upper_entries.contains(std::ffi::OsStr::new(".wh..wh..opq"))
            {
                let digest = tree::digest(&project.join(rel))?;
                let expected = &seal["roots"][rel.to_str().context("invalid workspace name")?];
                ensure!(
                    match expected.as_str() {
                        Some(known) => known == digest,
                        None => tree::digest(&lower)? == digest,
                    },
                    "dependency output {} differs from its sealed lower; user data retained",
                    project.join(rel).display()
                );
            }
            verified.push(rel.clone());
        }
    }
    Ok(Some(verified))
}
