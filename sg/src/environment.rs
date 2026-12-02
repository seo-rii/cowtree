//! Locally authorized Bun/SvelteKit preparation. Snapshot builders see only
//! package manifests and a frozen lock. Project hooks run in the destination.
mod inputs;
mod tree;

use anyhow::{bail, ensure, Context, Result};
use inputs::{load, Inputs};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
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
    crate::journal::save(path, value)
}

fn policy(common: &Path) -> PathBuf {
    common.join("cowtree/bun-policy.json")
}

pub fn enabled(common_dir: &Path) -> bool {
    policy(common_dir).is_file()
}

pub fn enable(common_dir: &Path, project: &Path) -> Result<()> {
    enable_with_paths(common_dir, project, &[])
}

pub fn enable_with_paths(common_dir: &Path, project: &Path, paths: &[PathBuf]) -> Result<()> {
    let current = policy(common_dir);
    let old: Value = if current.try_exists()? {
        crate::journal::read(&current)?
    } else {
        Value::Null
    };
    let allowlist = if paths.is_empty() {
        refresh_copy_source(common_dir, project, local_policy(common_dir, &old)?)?
    } else {
        validate_local(common_dir, project, paths)?
    };
    let input = if allowlist.is_null() {
        load(common_dir, project)?
    } else {
        let pending = pending_configs(common_dir, project, &allowlist, true)?;
        inputs::load_with_local_configs(common_dir, project, &pending)?
    };
    eprintln!("Bun/SvelteKit preparation permits bun install --frozen-lockfile --backend copyfile and each project's installed svelte-kit sync.");
    for (name, script) in &input.scripts {
        eprintln!("  {name}: {script}");
    }
    write_json(
        &policy(common_dir),
        &json!({
            "schema": 1, "adapter": ADAPTER, "authorization": input.authorization,
            "bun": StoredPath(input.bun), "lock_digest":input.lock_digest, "snapshot_policy": "validated",
            "copy_local":allowlist
        }),
    )
}

fn authorized(common: &Path, project: &Path) -> Result<Inputs> {
    let input = load(common, project)?;
    authorize_inputs(common, input)
}

fn authorize_inputs(common: &Path, mut input: Inputs) -> Result<Inputs> {
    let saved: Value = serde_json::from_slice(
        &fs::read(policy(common)).context("enable the bun-sveltekit preset first")?,
    )?;
    let saved_bun: StoredPath = serde_json::from_value(saved["bun"].clone())?;
    ensure!(saved["schema"] == 1 && saved["adapter"] == ADAPTER
        && saved["authorization"] == input.authorization && saved_bun.0 == input.bun,
        "Bun executable or authorized install inputs changed; review and run cowtree enable --preset bun-sveltekit");
    let allowlist = local_policy(common, &saved)?;
    if !allowlist.is_null() {
        use sha2::{Digest, Sha256};
        let mut ready = Sha256::new();
        tree::field(&mut ready, input.readiness_key.as_bytes());
        tree::field(&mut ready, &serde_json::to_vec(&allowlist)?);
        input.readiness_key = crate::journal::hex(&ready.finalize());
    }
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

fn inherit_locks(command: &mut Command, locks: &[&File]) {
    let fds: Vec<_> = locks.iter().map(|file| file.as_raw_fd()).collect();
    // SAFETY: the callers hold every File through spawn. Only the child
    // changes its descriptor flags, using the async-signal-safe fcntl.
    unsafe {
        command.pre_exec(move || {
            for &fd in &fds {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

fn run(mut command: Command, name: &str, locks: &[&File]) -> Result<()> {
    inherit_locks(&mut command, locks);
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
fn install(command: Command, name: &str, lease: &File, builder: Option<&File>) -> Result<()> {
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
                Ok(()) => {
                    let mut locks = vec![lease, permit];
                    locks.extend(builder);
                    return run(command, name, &locks);
                }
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
    lease: &File,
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
        // The builder name and owner marker bind the staging directory to the
        // per-key lock, which is also inherited by the installer subprocess.
        let id = Uuid::new_v4();
        let dir = store.join(format!(".builder-{}-{id}", input.key));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let stage = Temporary(dir);
        crate::journal::write(&stage.0.join("owner"), id.to_string().as_bytes())?;
        let builder = stage.0.join("project");
        private_dir(&builder)?;
        for (rel, bytes) in &input.files {
            let dest = builder.join(rel);
            private_dir(dest.parent().unwrap())?;
            fs::write(dest, bytes)?;
        }
        let mut command = input.install(&builder);
        command.arg("--ignore-scripts");
        install(command, "frozen snapshot install", lease, Some(&lock))?;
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

pub(crate) fn gc_staging(common: &Path) -> Result<()> {
    let store = common.join("cowtree/snapshots/deps");
    if !store.try_exists()? {
        return Ok(());
    }
    ensure!(
        store.canonicalize()? == store,
        "unexpected dependency store path"
    );
    for entry in fs::read_dir(&store)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((key, id)) = name
            .to_str()
            .and_then(|s| s.strip_prefix(".builder-"))
            .and_then(|s| s.split_once('-'))
        else {
            continue;
        };
        if checked_snapshot(common, key).is_err()
            || crate::journal::checked_uuid(id).is_err()
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let lock = crate::journal::lock(&store.join(format!("{key}.lock")))?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(fs::TryLockError::WouldBlock) => continue,
            Err(fs::TryLockError::Error(err)) => return Err(err.into()),
        }
        let path = entry.path();
        if !path.try_exists()? {
            continue;
        }
        let marker = path.join("owner");
        if marker.symlink_metadata().is_ok_and(|m| m.is_file())
            && fs::read(&marker)? == id.as_bytes()
        {
            fs::remove_dir_all(&path)?;
            File::open(&store)?.sync_all()?;
        } else if fs::read_dir(&path)?.next().is_none() {
            // The builder can die between mkdir and publishing its owner.
            fs::remove_dir(path)?;
        }
    }
    Ok(())
}

pub(crate) fn ensure_idle(common: &Path, project: &Path) -> Result<()> {
    let path = receipt(common, project)?.with_extension("lock");
    if path.try_exists()? {
        let file = crate::journal::lock(&path)?;
        file.try_lock()
            .context("CWT_WORKSPACE_BUSY environment preparation")?;
    }
    Ok(())
}

/// Verify a generated config in the package, including projects which extend
/// the Kit config at a custom outDir. Never classify custom directories as
/// disposable: they can also hold user-managed files.
fn kit_tsconfig(cwd: &Path) -> Result<PathBuf> {
    for config in ["tsconfig.json", "jsconfig.json"] {
        let path = cwd.join(config);
        if !path.is_file() {
            continue;
        }
        let Ok(config) = serde_json_lenient::from_slice::<Value>(&fs::read(path)?) else {
            continue;
        };
        let extends = &config["extends"];
        let values: Vec<_> = match extends {
            Value::Array(values) => values.iter().filter_map(Value::as_str).collect(),
            Value::String(s) => vec![s.as_str()],
            _ => vec![],
        };
        for value in values {
            let Some(rel) = value.strip_prefix("./") else {
                continue;
            };
            let path = Path::new(rel);
            if !path.ends_with("tsconfig.json") || tree::relative(path).is_err() {
                continue;
            }
            let parent = path.parent().unwrap();
            if parent.as_os_str().is_empty() || parent.starts_with("node_modules") {
                continue;
            }
            // ambient.d.ts is a companion output of SvelteKit sync.
            if cwd.join(parent).join("ambient.d.ts").is_file() && cwd.join(path).is_file() {
                tree::real_parents(cwd, path)?;
                ensure!(
                    cwd.join(path).symlink_metadata()?.is_file(),
                    "unexpected Kit output symlink"
                );
                return Ok(path.to_owned());
            }
        }
    }
    // JavaScript-only projects may have no user tsconfig. Identify the Kit
    // output by the companion files sync produced. Ignore nested projects
    // and ambiguity from multiple generated directories.
    let mut dirs = vec![PathBuf::new()];
    let mut outputs = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(cwd.join(&dir))? {
            let entry = entry?;
            let name = entry.file_name();
            if name == "node_modules" || name == ".git" || !entry.file_type()?.is_dir() {
                continue;
            }
            let next = dir.join(name);
            let child = cwd.join(&next);
            if child.join("package.json").is_file() {
                continue;
            }
            let tsconfig = child.join("tsconfig.json");
            if child.join("ambient.d.ts").is_file()
                && tsconfig.symlink_metadata().is_ok_and(|m| m.is_file())
            {
                outputs.push(next.join("tsconfig.json"));
            } else {
                dirs.push(next);
            }
        }
    }
    ensure!(outputs.len() == 1,
        "cannot identify the generated SvelteKit tsconfig in {}; reference it from the package tsconfig or jsconfig", cwd.display());
    Ok(outputs.pop().unwrap())
}

// Kit writes per-route declarations into outDir/types. A custom outDir may
// also contain private data, so observe just the generated names and keep
// cleanup ownership separate. Walk actual directories without following links.
fn kit_required_files(project: &Path, kit: &Path) -> Result<Vec<PathBuf>> {
    let tsconfig = kit.join(kit_tsconfig(&project.join(kit))?);
    let out = tsconfig.parent().context("missing Kit output directory")?;
    let mut files = vec![out.join("ambient.d.ts")];
    if project.join(out).join("non-ambient.d.ts").try_exists()? {
        files.push(out.join("non-ambient.d.ts"));
    }
    let types = out.join("types");
    match project.join(&types).symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_dir(), "unexpected Kit types directory");
            let mut dirs = vec![types];
            while let Some(dir) = dirs.pop() {
                for entry in fs::read_dir(project.join(&dir))? {
                    let entry = entry?;
                    let rel = dir.join(entry.file_name());
                    if entry.file_type()?.is_dir() {
                        dirs.push(rel);
                    } else if entry.file_name() == "$types.d.ts" {
                        ensure!(
                            entry.file_type()?.is_file(),
                            "unexpected Kit declaration symlink"
                        );
                        let declaration = fs::read_to_string(entry.path())?;
                        for name in [
                            "proxy+page",
                            "proxy+layout",
                            "proxy+page.server",
                            "proxy+layout.server",
                        ] {
                            if declaration.contains(&format!("import('./{name}.js')")) {
                                let proxy = ["ts", "tsx", "js", "jsx"]
                                    .into_iter()
                                    .map(|ext| dir.join(format!("{name}.{ext}")))
                                    .find(|path| {
                                        project
                                            .join(path)
                                            .symlink_metadata()
                                            .is_ok_and(|m| m.is_file())
                                    })
                                    .with_context(|| {
                                        format!(
                                            "Kit declaration {} references missing {name}",
                                            rel.display()
                                        )
                                    })?;
                                files.push(proxy);
                            }
                        }
                        files.push(rel);
                    }
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    files.push(tsconfig);
    files.sort();
    Ok(files)
}

// A missing Kit route cache, or a forced type rebuild, allows Kit to
// remove siblings of the generated files. Check its previous output before
// Bun lifecycle scripts as well as before our explicit sync.
fn kit_rebuild_metadata(project: &Path, kit: &Path, previous: &Value) -> Result<Option<PathBuf>> {
    let Some(saved) = previous["required_files"].as_array() else {
        return Ok(None);
    };
    let known = saved
        .iter()
        .filter_map(Value::as_str)
        .map(Path::new)
        .collect::<std::collections::BTreeSet<_>>();
    let config = match kit_tsconfig(&project.join(kit)) {
        Ok(config) => kit.join(config),
        Err(_) => {
            // A missing generated tsconfig/ambient file makes live detection
            // impossible. Use the last output recorded for this package.
            let mut configs = known.iter().copied().filter(|p| {
                p.ends_with("tsconfig.json")
                    && p.parent().and_then(Path::parent).is_some_and(|base| {
                        base.ancestors()
                            .find(|a| project.join(a).join("package.json").is_file())
                            == Some(kit)
                    })
            });
            let Some(config) = configs.next() else {
                return Ok(None);
            };
            ensure!(
                configs.next().is_none(),
                "ambiguous previous Kit output for {}",
                kit.display()
            );
            config.to_owned()
        }
    };
    if !known.contains(config.as_path()) {
        return Ok(None);
    }
    let types = config.parent().unwrap().join("types");
    let mut parent = project.to_owned();
    for part in tree::relative(&types)?.components() {
        parent.push(part);
        match parent.symlink_metadata() {
            Ok(meta) => ensure!(
                meta.is_dir(),
                "unexpected Kit directory {}",
                parent.display()
            ),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    let cache = types.join("route_meta_data.json");
    let metadata = match project.join(&cache).symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_file(), "unexpected Kit route metadata symlink");
            Some(
                serde_json::from_slice::<BTreeMap<String, Vec<String>>>(&fs::read(
                    project.join(&cache),
                )?)
                .context("unrecognized Kit route metadata; preserved")?,
            )
        }
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    // Even intact outputs may be rewritten when a route was edited or
    // removed. Check their siblings before every preparation that runs Kit.
    let mut dirs = vec![types.clone()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(project.join(&dir))? {
            let entry = entry?;
            let rel = dir.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(rel);
                continue;
            }
            let mut recorded = rel == cache || known.contains(rel.as_path());
            if !recorded && kind.is_file() {
                // The dev server or a Bun install script can generate an
                // entire new route after the previous receipt. Verify its
                // declaration against Kit's route metadata and source path.
                let declaration = dir.join("$types.d.ts");
                let stem = rel.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                let proxy = matches!(
                    stem,
                    "proxy+page" | "proxy+layout" | "proxy+page.server" | "proxy+layout.server"
                ) && matches!(
                    rel.extension().and_then(|s| s.to_str()),
                    Some("ts" | "tsx" | "js" | "jsx")
                );
                if (rel == declaration || proxy)
                    && project
                        .join(&declaration)
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file())
                {
                    let content = fs::read_to_string(project.join(&declaration))?;
                    let id = content
                        .lines()
                        .find_map(|line| line.strip_prefix("type RouteId = '")?.strip_suffix("';"));
                    let route_dir = dir.strip_prefix(&types)?;
                    let generated = content
                        .starts_with("import type * as Kit from '@sveltejs/kit';")
                        && id.is_some_and(|id| {
                            metadata
                                .as_ref()
                                .is_some_and(|routes| routes.contains_key(id))
                                && id
                                    .strip_prefix('/')
                                    .is_some_and(|route| route_dir.ends_with(route))
                        })
                        && project.join(kit).join(route_dir).is_dir();
                    // Layout 3 omitted the proxy imported by a recorded declaration.
                    let legacy = previous["layout"] == 3 && known.contains(declaration.as_path());
                    recorded = (generated && rel == declaration)
                        || ((generated || legacy)
                            && proxy
                            && content.contains(&format!("import('./{stem}.js')")));
                }
            }
            ensure!(kind.is_file() && recorded,
                "Kit type regeneration could remove {}; preserve it outside the generated types directory before preparing", rel.display());
        }
    }
    let incomplete = known.iter().any(|path| {
        path.starts_with(&types)
            && !project
                .join(path)
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
    });
    if metadata.is_none()
        || (!incomplete && (previous["layout"] == 4 || kit_required_files(project, kit).is_ok()))
    {
        return Ok(None);
    }
    Ok(Some(project.join(cache)))
}

fn sync_kit(
    project: &Path,
    kit: &Path,
    previous: &Value,
    command: Command,
    lease: &File,
) -> Result<()> {
    let Some(path) = kit_rebuild_metadata(project, kit, previous)? else {
        return run(command, "svelte-kit sync", &[lease]);
    };
    let stage = Temporary::create(path.parent().unwrap().parent().unwrap())?;
    fs::rename(&path, stage.0.join("metadata"))?;
    let result = run(command, "svelte-kit sync", &[lease]);
    if path
        .symlink_metadata()
        .is_err_and(|e| e.kind() == ErrorKind::NotFound)
    {
        fs::rename(stage.0.join("metadata"), path)?;
    }
    result
}

pub fn prepare(common_dir: &Path, project: &Path) -> Result<EnvironmentReport> {
    let receipt = receipt(common_dir, project)?;
    let lease = crate::journal::lock(&receipt.with_extension("lock"))?;
    lease
        .try_lock()
        .context("CWT_WORKSPACE_BUSY environment preparation")?;
    let policy: Value = crate::journal::read(&policy(common_dir))?;
    let allowlist = local_policy(common_dir, &policy)?;
    if !allowlist.is_null() {
        let pending = pending_configs(common_dir, project, &allowlist, false)?;
        authorize_inputs(
            common_dir,
            inputs::load_with_local_configs(common_dir, project, &pending)?,
        )?;
        copy_local(common_dir, project, &allowlist)?;
    }
    let input = authorized(common_dir, project)?;
    let previous = read_receipt(&receipt)?;
    for kit in &input.kits {
        kit_rebuild_metadata(project, kit, &previous)?;
    }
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
        if let Some(warm) = prepare_snapshot(common_dir, project, &input, approved_lock, &lease)? {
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
        install(command, "workspace-local frozen install", &lease, None)?;
    }
    let mut kit_files = std::collections::BTreeSet::new();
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
        sync_kit(project, kit, &previous, command, &lease)?;
        kit_files.extend(kit_required_files(project, kit)?);
    }
    // With unchanged inputs, a successful incremental sync must restore the
    // declarations it previously produced before replacing their receipt.
    if previous["key"] == input.readiness_key {
        if let Some(files) = previous["required_files"].as_array() {
            for file in files {
                let rel = tree::relative(Path::new(
                    file.as_str().context("invalid Kit file receipt")?,
                ))?;
                ensure!(
                    kit_files.contains(rel),
                    "Kit sync did not restore {}",
                    rel.display()
                );
            }
        }
    }
    for rel in &kit_files {
        tree::real_parents(project, rel)?;
        ensure!(
            project.join(rel).symlink_metadata()?.is_file(),
            "invalid Kit output {}",
            rel.display()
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
    let required: Vec<_> = outputs
        .iter()
        .filter(|rel| project.join(rel).exists())
        .collect();
    // Dev dependencies are part of the development-readiness contract.
    // Missing optional/platform-specific packages are permitted. A declared
    // package can resolve from this workspace or any ancestor up to the root.
    let mut installed = std::collections::BTreeSet::new();
    for (dir, packages) in &input.direct_packages {
        for (name, mandatory) in packages {
            let candidate = dir
                .ancestors()
                .map(|base| base.join("node_modules").join(name))
                .find(|rel| project.join(rel).join("package.json").is_file());
            if let Some(rel) = candidate {
                installed.insert(rel);
            } else {
                ensure!(
                    !mandatory,
                    "required Bun dependency {name} is missing in {}",
                    project.join(dir).display()
                );
            }
        }
    }
    // An existing node_modules may contain user files. Verify installed
    // packages there without ever granting cleanup ownership of their root.
    let mut package_digests = serde_json::Map::new();
    let root = project.canonicalize()?;
    for rel in &installed {
        let path = root.join(rel).canonicalize()?;
        let target = path
            .strip_prefix(&root)
            .context("dependency resolves outside workspace")?;
        if target
            .components()
            .any(|part| part.as_os_str() == "node_modules")
            && !roots.keys().any(|owned| target.starts_with(owned))
        {
            package_digests.insert(
                rel.to_str().context("invalid package path")?.into(),
                json!({"target":target, "digest":tree::digest(&path)?}),
            );
        }
    }
    write_json(
        &receipt,
        &json!({"schema":1, "layout":4, "key":input.readiness_key, "roots":roots, "required":required,
            "required_files":kit_files, "packages":installed, "package_digests":package_digests}),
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
    if saved["layout"] != 4 {
        return Ok(false);
    }
    let root = project.canonicalize()?;
    let policy = crate::journal::read(&policy(common))?;
    let copies = local_policy(common, &policy)?;
    if !copies.is_null() {
        let paths: Vec<StoredPath> = serde_json::from_value(copies["paths"].clone())?;
        for StoredPath(path) in paths {
            tree::real_parents(&root, tree::relative(&path)?)?;
            if !root
                .join(path)
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
            {
                return Ok(false);
            }
        }
    }
    for name in ["required", "packages", "required_files"] {
        let Some(required) = saved[name].as_array() else {
            return Ok(false);
        };
        for value in required {
            let rel = tree::relative(Path::new(value.as_str().context("invalid output receipt")?))?;
            tree::real_parents(&root, rel)?;
            let path = root.join(rel);
            let present = match name {
                "packages" => {
                    path.join("package.json").is_file() && path.canonicalize()?.starts_with(&root)
                }
                "required_files" => path.symlink_metadata().is_ok_and(|m| m.is_file()),
                _ => path.symlink_metadata().is_ok_and(|m| m.is_dir()),
            };
            if !present {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

pub(crate) fn verify_outputs(common: &Path, project: &Path) -> Result<()> {
    ensure!(
        outputs_present(common, project)?,
        "environment outputs missing at {}",
        project.display()
    );
    let saved = read_receipt(&receipt(common, project)?)?;
    for (name, expected) in saved["roots"].as_object().unwrap() {
        let rel = tree::relative(Path::new(name))?;
        tree::real_parents(project, rel)?;
        ensure!(
            tree::digest(&project.join(rel))?
                == expected.as_str().context("invalid output digest")?,
            "environment output changed at {}",
            project.join(rel).display()
        );
    }
    let root = project.canonicalize()?;
    for (name, info) in saved["package_digests"]
        .as_object()
        .context("missing package verification receipt")?
    {
        let rel = tree::relative(Path::new(name))?;
        let target = tree::relative(Path::new(
            info["target"].as_str().context("missing package target")?,
        ))?;
        let path = root.join(rel).canonicalize()?;
        ensure!(
            path == root.join(target) && tree::digest(&path)? == info["digest"],
            "environment output changed at {}",
            root.join(rel).display()
        );
    }
    Ok(())
}

const WRAPPER: &str = r#"#!/bin/sh
export BUN_INSTALL_CACHE_DIR="$COWTREE_BUN_CACHE"
case "${1-}" in
  install|i|ci|add|a|update|remove|rm|uninstall)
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
    let path = policy(common);
    let mut saved: Value = crate::journal::read(&path)?;
    saved["copy_local"] = validate_local(common, project, paths)?;
    write_json(&path, &saved)
}

fn validate_local(common: &Path, project: &Path, paths: &[PathBuf]) -> Result<Value> {
    let source = project.canonicalize()?;
    let admin = copy_source_admin(common, &source)?;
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
    let identity =
        source_identity(common, &admin, true)?.context("missing copy source identity")?;
    Ok(json!({"schema":1, "source":StoredPath(source), "paths":paths, "source_id":identity}))
}

fn copy_source_admin(common: &Path, source: &Path) -> Result<PathBuf> {
    let out = crate::git_runner::command(source)?
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    ensure!(
        out.status.success(),
        "local copy source checkout is unavailable"
    );
    use std::os::unix::ffi::OsStrExt;
    let root = std::ffi::OsStr::from_bytes(
        out.stdout
            .strip_suffix(b"\n")
            .context("invalid checkout root")?,
    );
    ensure!(
        Path::new(root).canonicalize()? == source,
        "local copy source is no longer the checkout root"
    );
    Ok(receipt(common, source)?
        .parent()
        .context("missing source registration")?
        .to_owned())
}

// A linked worktree's admin basename or inode can be reused. A marker in
// the registration follows moves and survives overlay remounts.
fn source_identity(common: &Path, admin: &Path, create: bool) -> Result<Option<String>> {
    if common.canonicalize()? == admin {
        return Ok(Some("primary".into()));
    }
    let marker = admin.join("cowtree-copy-source-id");
    let _guard = if create {
        let lock = crate::journal::lock(&admin.join("cowtree-copy-source.lock"))?;
        lock.lock()?;
        Some(lock)
    } else {
        None
    };
    match fs::read_to_string(&marker) {
        Ok(id) => {
            crate::journal::checked_uuid(&id)?;
            Ok(Some(id))
        }
        Err(e) if e.kind() == ErrorKind::NotFound && create => {
            let id = Uuid::new_v4().to_string();
            crate::journal::write(&marker, id.as_bytes())?;
            Ok(Some(id))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn checked_copy_source(common: &Path, cfg: &Value) -> Result<PathBuf> {
    ensure!(cfg["schema"] == 1, "unknown local allowlist schema");
    let StoredPath(source) = serde_json::from_value(cfg["source"].clone())?;
    let admin = copy_source_admin(common, &source)?;
    if let Some(value) = cfg.get("source_id") {
        let id = value.as_str().context("invalid copy source identity")?;
        ensure!(
            source_identity(common, &admin, false)?.as_deref() == Some(id),
            "local copy source belongs to a different worktree; review --copy-local paths"
        );
    }
    Ok(source)
}

fn refresh_copy_source(common: &Path, project: &Path, cfg: Value) -> Result<Value> {
    if cfg.is_null() {
        return Ok(cfg);
    }
    ensure!(cfg["schema"] == 1, "unknown local allowlist schema");
    let paths: Vec<StoredPath> = serde_json::from_value(cfg["paths"].clone())?;
    let paths: Vec<_> = paths.into_iter().map(|p| p.0).collect();
    // Re-enabling from a different checkout keeps the original source.
    // A moved checkout must still have the identity saved in its grant.
    let source = match checked_copy_source(common, &cfg) {
        Ok(source) => source,
        Err(error) => {
            let root = project.canonicalize()?;
            let id = source_identity(common, &copy_source_admin(common, &root)?, false)?;
            ensure!(id.is_some() && cfg["source_id"].as_str() == id.as_deref(),
                "local copy source changed ({error}); enable with explicit --copy-local paths to select a new source");
            root
        }
    };
    validate_local(common, &source, &paths)
}

fn pending_configs(
    common: &Path,
    project: &Path,
    cfg: &Value,
    enabling: bool,
) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    let source = checked_copy_source(common, cfg)?;
    let paths: Vec<StoredPath> = serde_json::from_value(cfg["paths"].clone())?;
    let mut pending = BTreeMap::new();
    for StoredPath(rel) in paths {
        if !matches!(
            rel.to_str(),
            Some(".npmrc" | "bunfig.toml" | "pnpm-workspace.yaml")
        ) {
            continue;
        }
        let present = project.join(&rel).try_exists()?;
        if present && (!enabling || source == project) {
            continue;
        }
        tree::real_parents(&source, &rel)?;
        let path = source.join(&rel);
        ensure!(
            path.symlink_metadata()?.is_file(),
            "non-regular allowlist source"
        );
        untracked(&source, &rel)?;
        untracked(project, &rel)?;
        let bytes = fs::read(path)?;
        if present {
            tree::real_parents(project, &rel)?;
            let local = project.join(&rel);
            ensure!(local.symlink_metadata()?.is_file() && fs::read(&local)? == bytes,
                "{} differs from the granted copy source; enable from the source checkout or review --copy-local", local.display());
        } else {
            pending.insert(rel, bytes);
        }
    }
    Ok(pending)
}

fn local_policy(common: &Path, saved: &Value) -> Result<Value> {
    if let Some(allowlist) = saved.get("copy_local") {
        return Ok(allowlist.clone());
    }
    let legacy = common.join("cowtree/copy-local.json");
    if legacy.try_exists()? {
        crate::journal::read(&legacy)
    } else {
        Ok(Value::Null)
    }
}

fn copy_local(common: &Path, project: &Path, cfg: &Value) -> Result<()> {
    let source = checked_copy_source(common, cfg)?;
    let source = source.as_path();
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
    if !enabled(common) || !local_policy(common, &crate::journal::read(&policy(common))?)?.is_null()
    {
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

pub(crate) fn pinned_lower(common: &Path, key: &str, id: &str) -> Result<PathBuf> {
    crate::journal::checked_uuid(id)?;
    let snapshot = checked_snapshot(common, key)?;
    let lock = crate::journal::lock(&snapshot.with_extension("lock"))?;
    lock.lock()?;
    ensure!(
        fs::read(snapshot.join("pins").join(id))? == id.as_bytes(),
        "CWT_RECOVERY_REQUIRED missing workspace dependency pin"
    );
    check_seal(&snapshot, key)?;
    Ok(snapshot.join("tree"))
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
