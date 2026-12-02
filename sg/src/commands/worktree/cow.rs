use super::locks::{process_alive, temp_owner, BaselineBuildClaim};
use super::repo::{git_command_at, git_failure, git_output_at, run_command, state_dir};
use super::RepoContext;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

const BASELINE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Cap on per-file clone workers. Reflink clones are metadata operations, so
/// a handful of threads saturates the filesystem's allocation structures and
/// more only adds contention.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const CLONE_WORKERS_MAX: usize = 8;

pub(super) fn clone_supported(common_git_dir: &Path, destination_dir: &Path) -> Result<bool> {
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (common_git_dir, destination_dir);
        return Ok(false);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let cache = super::overlay::probe_cache(common_git_dir, destination_dir, false)?;
        if let Some(usable) = super::overlay::cached_probe(&cache) {
            return Ok(usable);
        }
        let probe = state_dir(common_git_dir).join("clone-probes");
        fs::create_dir_all(&probe)?;
        // The source names its process and its destination, so `prune` can
        // clear both after a kill; see `remove_dead_probes`.
        let token = format!("{}.{}", std::process::id(), Uuid::new_v4());
        let source = probe.join(format!("{token}.source"));
        let destination = super::repo::absolute_path(destination_dir.join(probe_name(&token)))?;
        fs::write(&source, destination.as_os_str().as_encoded_bytes())?;
        // Probe with the exact operation `clone_tree` performs, so a positive
        // probe can never select a clone mechanism that then fails.
        let original = destination.as_os_str().as_encoded_bytes();
        let cloned = clone_file(&source, &destination).and_then(|()| {
            fs::write(&destination, b"independent")?;
            if fs::read(&source)? != original {
                return Err(std::io::Error::other("clone did not isolate writes"));
            }
            Ok(())
        });
        let _ = fs::remove_file(&destination);
        let _ = fs::remove_file(&source);
        let usable = match cloned {
            Ok(()) => Ok(true),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
                ) =>
            {
                Err(error.into())
            }
            // The destination could not be written at all, so the clone was
            // never attempted: that is no verdict on the filesystem.
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                Err(error).with_context(|| {
                    format!("write a clone probe in {}", destination_dir.display())
                })
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::Unsupported
                    || matches!(error.raw_os_error(), Some(18 | 22 | 25 | 45 | 95)) =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }?;
        super::overlay::save_probe(&cache, usable)?;
        Ok(usable)
    }
}

fn probe_name(token: &str) -> String {
    format!(".simgit-clone-probe-{token}")
}

/// Remove what killed `clone_supported` calls left: each source under
/// `clone-probes/` names its process and the probe it cloned to. A live
/// process's are kept, and so are an older simgit's, which name no process.
pub(super) fn remove_dead_probes(common_git_dir: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(sources) = fs::read_dir(state_dir(common_git_dir).join("clone-probes")) else {
        return;
    };
    for source in sources.flatten().map(|entry| entry.path()) {
        let Some(token) = source
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".source"))
        else {
            continue;
        };
        if temp_owner(token, '.').is_none_or(process_alive) {
            continue;
        }
        let Ok(recorded) = fs::read(&source) else {
            continue;
        };
        let destination = Path::new(std::ffi::OsStr::from_bytes(&recorded));
        // Only ever the probe this source made, whatever the file says.
        let names_probe = destination.is_absolute()
            && destination.file_name() == Some(probe_name(token).as_ref());
        let cleared = !names_probe
            || match fs::remove_file(destination) {
                Ok(()) => true,
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            };
        // Keep the record of a probe that could not be removed, to retry.
        if cleared {
            let _ = fs::remove_file(&source);
        }
    }
}

/// Clone one file's extents with the `FICLONE` ioctl — the operation behind
/// `cp --reflink=always`, without spawning a process per tree.
#[cfg(target_os = "linux")]
fn clone_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    /// `_IOW(0x94, 9, int)` from `linux/fs.h`.
    const FICLONE: std::ffi::c_ulong = 0x4004_9409;
    extern "C" {
        fn ioctl(fd: std::ffi::c_int, request: std::ffi::c_ulong, ...) -> std::ffi::c_int;
    }

    let from = fs::File::open(source)?;
    let mode = from.metadata()?.mode();
    let to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(destination)?;
    // SAFETY: both descriptors are owned and open for the duration of the
    // call; FICLONE reads extents from `from` and links them into `to`.
    if unsafe { ioctl(to.as_raw_fd(), FICLONE, from.as_raw_fd()) } != 0 {
        let error = std::io::Error::last_os_error();
        let _ = fs::remove_file(destination);
        return Err(error);
    }
    // The mode passed to `create_new` is filtered by the umask; re-assert the
    // baseline's mode so the executable bit always survives the clone.
    to.set_permissions(fs::Permissions::from_mode(mode))
}

/// Clone one path with `clonefile(2)`. Files and directory trees alike; the
/// destination must not exist.
#[cfg(target_os = "macos")]
fn clone_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::ffi::{c_char, CString};
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn clonefile(source: *const c_char, destination: *const c_char, flags: u32) -> i32;
    }

    let nul = |_| std::io::Error::from(std::io::ErrorKind::InvalidInput);
    let from = CString::new(source.as_os_str().as_bytes()).map_err(nul)?;
    let to = CString::new(destination.as_os_str().as_bytes()).map_err(nul)?;
    // SAFETY: both pointers are NUL-terminated and outlive the call, and
    // clonefile only reads them.
    if unsafe { clonefile(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// A shared or exclusive hold on the baseline cache, released on drop, or by
/// the kernel when the process dies, so it can never be stranded.
///
/// Allocations hold it shared from publishing or reusing a baseline until they
/// no longer read from it. `prune` takes it exclusively, without waiting, only
/// to move the baselines it drops out of the way. A baseline an allocation is
/// using is therefore never removed underneath it.
pub(super) struct BaselineCacheLock {
    _file: fs::File,
}

impl BaselineCacheLock {
    /// Wait for a shared hold. `prune` holds the lock exclusively only for a
    /// few renames, so this wait is short.
    fn shared(common_git_dir: &Path) -> Result<Self> {
        let file = cache_lock_file(common_git_dir)?;
        file.lock_shared().context("lock the baseline cache")?;
        Ok(Self { _file: file })
    }

    /// An exclusive hold, or `None` while any allocation holds it shared.
    pub(super) fn try_exclusive(common_git_dir: &Path) -> Result<Option<Self>> {
        let file = cache_lock_file(common_git_dir)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error).context("lock the baseline cache"),
        }
    }
}

fn cache_lock_file(common_git_dir: &Path) -> Result<fs::File> {
    let directory = state_dir(common_git_dir);
    fs::create_dir_all(&directory)?;
    let path = directory.join("baselines.lock");
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))
}

/// A published baseline tree, with the shared cache lock that keeps `prune`
/// from removing it. Keep it until nothing reads from the tree any more.
pub(super) struct Baseline {
    pub(super) tree: PathBuf,
    _lock: BaselineCacheLock,
}

fn is_published(final_dir: &Path) -> bool {
    [final_dir.to_path_buf(), final_dir.join("tree")]
        .iter()
        .all(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
        && ["ready", "manifest.json", "index"].iter().all(|name| {
            final_dir
                .join(name)
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
        })
}

pub(super) fn checkout_config(worktree: &Path) -> Result<Vec<u8>> {
    let config = git_output_at(worktree, ["config", "-z", "--list"])?;
    if !config.status.success() {
        return Err(git_failure("read checkout configuration", &config));
    }
    Ok(config.stdout)
}

pub(super) fn index_hook_possible(
    worktree: &Path,
    config: &[u8],
    common_dir: Option<&Path>,
) -> Result<bool> {
    let mut hook_dir = None;
    for row in config.split(|&b| b == 0) {
        let mut fields = row.splitn(2, |&b| b == b'\n');
        let key = fields.next().unwrap_or_default();
        let value = fields.next().unwrap_or_default();
        if key.starts_with(b"hook.") && key.ends_with(b".event") && value == b"post-index-change" {
            return Ok(true);
        }
        if key == b"core.hookspath" {
            hook_dir = Some(Path::new(OsStr::from_bytes(value)));
        }
    }
    // The target commit can supply a relative hook after files appear.
    if hook_dir.is_some_and(Path::is_relative) {
        return Ok(true);
    }
    let path = if let Some(dir) = hook_dir {
        dir.join("post-index-change")
    } else if let Some(common) = common_dir {
        common.join("hooks/post-index-change")
    } else {
        let file = git_output_at(
            worktree,
            ["rev-parse", "--git-path", "hooks/post-index-change"],
        )?;
        if !file.status.success() {
            return Err(git_failure("locate post-index-change hook", &file));
        }
        let path = file
            .stdout
            .strip_suffix(b"\n")
            .context("invalid Git hook path")?;
        worktree.join(OsStr::from_bytes(path))
    };
    Ok(match path.metadata() {
        Ok(meta) => meta.is_file() && meta.mode() & 0o111 != 0,
        Err(e) => !matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    })
}

/// Return `commit`'s published baseline, building it first if needed.
///
/// Building runs without the lock, in a unique temporary directory that
/// `prune` leaves alone until it is a week old, so a slow first checkout never
/// holds `prune` off. Publishing is one atomic rename: concurrent losers
/// discard their tree and use the winner's. A published baseline is never
/// mutated, and only `prune`, holding the lock exclusively, removes one.
/// An arbitrary filter can read its cwd, the network or the clock. Native Git
/// also owns sparse indexes and conditional includes evaluated for this path.
pub(super) fn recipe_cacheable(repo: &RepoContext) -> Result<bool> {
    // Files hydrated through a replacement blob can have different bytes
    // from the object ID stored in the index. Let Git create its matching
    // working tree and stat data in a single checkout.
    let namespace =
        std::env::var_os("GIT_REPLACE_REF_BASE").unwrap_or_else(|| "refs/replace/".into());
    let replacements = git_command_at(&repo.top_level)?
        .args(["for-each-ref", "--count=1", "--format=%(objectname)", "--"])
        .arg(namespace)
        .output()?;
    if !replacements.status.success() {
        return Err(git_failure("inspect replacement refs", &replacements));
    }
    if !replacements.stdout.is_empty() {
        return Ok(false);
    }
    let config = checkout_config(&repo.top_level)?;
    if index_hook_possible(&repo.top_level, &config, Some(&repo.common_git_dir))? {
        return Ok(false);
    }
    for row in config.split(|&b| b == 0) {
        let key = row.split(|&b| b == b'\n').next().unwrap_or_default();
        if key.starts_with(b"filter.")
            || key.starts_with(b"includeif.")
            || matches!(
                key,
                b"core.sparsecheckout"
                    | b"core.sparsecheckoutcone"
                    | b"core.fsmonitor"
                    | b"core.splitindex"
                    | b"core.symlinks"
            )
        {
            return Ok(false);
        }
    }
    let configured = git_output_at(
        &repo.top_level,
        ["config", "-z", "--path", "--get", "core.attributesFile"],
    )?;
    let relative_attributes = configured.status.success() && !configured.stdout.starts_with(b"/");
    Ok(!relative_attributes
        && [
            "GIT_INDEX_FILE",
            "GIT_ATTR_SOURCE",
            "GIT_ATTR_SYSTEM",
            "GIT_ATTR_GLOBAL",
            "GIT_CONFIG_PARAMETERS",
        ]
        .iter()
        .all(|v| std::env::var_os(v).is_none()))
}

fn recipe_key(repo: &RepoContext, commit: &str) -> Result<String> {
    let mut hash = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    };
    // A child reads its inherited mask without changing this process's mask
    // while sibling threads may be creating files.
    let mask = std::process::Command::new("/bin/sh")
        .args(["-c", "umask"])
        .output()?;
    anyhow::ensure!(mask.status.success(), "could not read checkout umask");
    // Older snapshots omitted the effective system attributes policy.
    field(b"simgit-source-v5");
    field(&mask.stdout);
    field(repo.common_git_dir.as_os_str().as_encoded_bytes());
    field(std::env::consts::OS.as_bytes());
    field(commit.as_bytes());
    for args in [
        vec!["config", "--null", "--list"],
        vec!["rev-parse", "--show-object-format"],
        vec!["version"],
    ] {
        let output = git_command_at(&repo.top_level)?.args(args).output()?;
        if !output.status.success() {
            return Err(git_failure("read checkout recipe", &output));
        }
        field(&output.stdout);
    }
    let tree = git_output_at(
        &repo.top_level,
        ["rev-parse", &format!("{commit}^{{tree}}")],
    )?;
    if !tree.status.success() {
        return Err(git_failure("resolve source tree", &tree));
    }
    field(&tree.stdout);
    let mut attrs = vec![repo.common_git_dir.join("info/attributes")];
    let system = git_output_at(&repo.top_level, ["var", "GIT_ATTR_SYSTEM"])?;
    match system.status.code() {
        Some(0) => {
            let path = system
                .stdout
                .strip_suffix(b"\n")
                .context("invalid Git system attributes path")?;
            attrs.push(PathBuf::from(OsStr::from_bytes(path)));
        }
        Some(1) => (), // System attributes disabled by Git.
        Some(129) => {
            // Git before 2.42 cannot report its system attributes path. Let
            // its boolean parser handle values such as "0", "no" and "off".
            let disabled = if let Some(value) = std::env::var_os("GIT_ATTR_NOSYSTEM") {
                let mut config = std::ffi::OsString::from("cowtree.nosystem=");
                config.push(value);
                let flag = git_command_at(&repo.top_level)?
                    .arg("-c")
                    .arg(config)
                    .args(["config", "--type=bool", "--get", "cowtree.nosystem"])
                    .output()?;
                if !flag.status.success() {
                    return Err(git_failure("read system attributes policy", &flag));
                }
                flag.stdout == b"true\n"
            } else {
                false
            };
            if !disabled {
                attrs.push(PathBuf::from("/etc/gitattributes"));
                attrs.push(PathBuf::from("/usr/local/etc/gitattributes"));
            }
        }
        _ => return Err(git_failure("locate system attributes", &system)),
    }
    let configured = git_output_at(
        &repo.top_level,
        ["config", "-z", "--path", "--get", "core.attributesFile"],
    )?;
    if configured.status.success() {
        let name = configured
            .stdout
            .strip_suffix(&[0])
            .context("invalid Git attributes path")?;
        let path = Path::new(std::ffi::OsStr::from_bytes(name));
        anyhow::ensure!(
            path.is_absolute(),
            "relative core.attributesFile requires native checkout"
        );
        attrs.push(path.to_owned());
    } else if configured.status.code() == Some(1) {
        if let Some(home) = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
        {
            attrs.push(home.join("git/attributes"));
        }
    } else {
        return Err(git_failure("read attributes path", &configured));
    }
    for path in attrs {
        field(path.as_os_str().as_encoded_bytes());
        match fs::read(path) {
            Ok(bytes) => {
                field(b"present");
                field(&bytes);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => field(b"absent"),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(format!(
        "{commit}-{}",
        crate::journal::hex(&hash.finalize())
    ))
}

/// Byte paths in the seal preserve non-UTF-8 names and link targets.
fn source_manifest(tree: &Path) -> Result<serde_json::Value> {
    fn collect(tree: &Path, dir: &Path, rows: &mut Vec<serde_json::Value>) -> Result<()> {
        let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let relative = path.strip_prefix(tree)?.as_os_str().as_encoded_bytes();
            let meta = fs::symlink_metadata(&path)?;
            let mut row = serde_json::json!({"path":relative, "mode": meta.mode()});
            if meta.is_dir() {
                row["type"] = "directory".into();
                rows.push(row);
                collect(tree, &path, rows)?;
            } else if meta.is_file() {
                row["type"] = "file".into();
                let mut hasher = Sha256::new();
                use std::io::Read;
                let mut file = fs::File::open(&path)?;
                let mut buffer = [0; 64 * 1024];
                loop {
                    let n = file.read(&mut buffer)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buffer[..n]);
                }
                row["sha256"] = crate::journal::hex(&hasher.finalize()).into();
                rows.push(row);
            } else if meta.is_symlink() {
                row["type"] = "symlink".into();
                row["target"] =
                    serde_json::json!(fs::read_link(&path)?.as_os_str().as_encoded_bytes());
                rows.push(row);
            } else {
                bail!("unexpected source file type in {}", path.display());
            }
        }
        Ok(())
    }
    let mut rows = Vec::new();
    collect(tree, tree, &mut rows)?;
    Ok(serde_json::json!({"schema":1,"entries":rows}))
}

pub(crate) fn verify_source(common: &Path, key: &str) -> Result<()> {
    let (commit, digest) = key.split_once('-').context("invalid source key")?;
    anyhow::ensure!(
        is_object_id(commit) && digest.len() == 64 && is_object_id(digest),
        "invalid source key"
    );
    let dir = state_dir(common).join("baselines").join(key);
    anyhow::ensure!(
        is_published(&dir),
        "CWT_RECOVERY_REQUIRED: incomplete source snapshot {}",
        dir.display()
    );
    let expected: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)?;
    anyhow::ensure!(
        source_manifest(&dir.join("tree"))? == expected,
        "CWT_RECOVERY_REQUIRED: source snapshot integrity failure at {}",
        dir.display()
    );
    Ok(())
}

/// Flush the immutable tree and its containing directory before publication.
/// Symlinks persist via their parent directory, never by opening their targets.
fn flush_tree(dir: &Path) -> Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let ty = e.file_type()?;
        if ty.is_dir() {
            flush_tree(&e.path())?;
        } else if ty.is_file() {
            fs::File::open(e.path())?.sync_all()?;
        }
    }
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

pub(super) fn ensure_baseline(repo: &RepoContext, commit: &str) -> Result<Baseline> {
    let root = state_dir(&repo.common_git_dir).join("baselines");
    let key = recipe_key(repo, commit)?;
    let final_dir = root.join(&key);
    let final_tree = final_dir.join("tree");

    let lock = BaselineCacheLock::shared(&repo.common_git_dir)?;
    if is_published(&final_dir) {
        return reuse_published(&final_dir, final_tree, lock);
    }
    // Publishing is atomic and `prune` only moves baselines while it holds
    // the lock exclusively, so under the shared lock a partial entry is damage.
    if final_dir.exists() {
        bail!(
            "cached baseline {} is incomplete; run `simgit prune --all`",
            final_dir.display()
        );
    }
    drop(lock);

    // Build once: whoever holds the claim builds, and those waiting behind it
    // find the published baseline when they get it.
    let _build = BaselineBuildClaim::acquire(repo, &key)?;
    let lock = BaselineCacheLock::shared(&repo.common_git_dir)?;
    if is_published(&final_dir) {
        return reuse_published(&final_dir, final_tree, lock);
    }
    drop(lock);

    fs::create_dir_all(&root)?;
    let temporary = root.join(format!(".{key}.{}.{}", std::process::id(), Uuid::new_v4()));
    let cache = temporary.join("cache");
    let temporary_tree = cache.join("tree");
    let built = fs::create_dir_all(&temporary_tree)
        .map_err(anyhow::Error::from)
        .and_then(|()| materialize_baseline(repo, commit, &temporary_tree))
        .and_then(|()| {
            Ok(fs::write(
                cache.join("manifest.json"),
                serde_json::to_vec(&source_manifest(&temporary_tree)?)?,
            )?)
        })
        .and_then(|()| {
            anyhow::ensure!(
                recipe_key(repo, commit)? == key,
                "checkout recipe changed during snapshot build"
            );
            Ok(fs::write(cache.join("ready"), commit)?)
        })
        // A published baseline never changes, so its size is measured once.
        .and_then(|()| {
            Ok(fs::write(
                cache.join("size"),
                tree_size(&cache).to_string(),
            )?)
        })
        .and_then(|()| flush_tree(&cache));
    if let Err(error) = built {
        let _ = fs::remove_dir_all(&temporary);
        return Err(error);
    }

    let lock = match BaselineCacheLock::shared(&repo.common_git_dir) {
        Ok(lock) => lock,
        Err(error) => {
            let _ = fs::remove_dir_all(&temporary);
            return Err(error);
        }
    };
    let published = match fs::rename(&cache, &final_dir) {
        Ok(()) => fs::File::open(&root)?
            .sync_all()
            .context("flush published baseline directory"),
        // Another process won the atomic publish race.
        Err(_) if is_published(&final_dir) => Ok(()),
        Err(error) => Err(error).with_context(|| format!("publish baseline {commit}")),
    };
    let _ = fs::remove_dir_all(&temporary);
    published.map(|()| Baseline {
        tree: final_tree,
        _lock: lock,
    })
}

/// Hand out a published baseline, marking it used for `prune`'s idle age.
fn reuse_published(final_dir: &Path, tree: PathBuf, lock: BaselineCacheLock) -> Result<Baseline> {
    touch(&final_dir.join("last-used"))?;
    Ok(Baseline { tree, _lock: lock })
}

fn materialize_baseline(repo: &RepoContext, commit: &str, destination: &Path) -> Result<()> {
    let index = destination
        .parent()
        .context("baseline destination has no parent")?
        .join("index");
    let admin = super::registry::worktree_admin_dir(&repo.top_level)?;
    let mut read_tree = git_command_at(&repo.top_level)?;
    read_tree
        .args(crate::git_runner::PRIVATE_INDEX_CONFIG)
        .env("GIT_INDEX_FILE", &index)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .arg("--git-dir")
        .arg(&admin)
        .args(["read-tree", commit]);
    run_command(&mut read_tree, "initialize baseline index")?;

    // `-u` records each file's stat data in the baseline index. A worktree
    // cloned from this tree can then adopt that index and skip Git's initial
    // full rescan; see `populate_cow_worktree`. The index is published with
    // the tree and shares its lifetime.
    let mut checkout = git_command_at(&repo.top_level)?;
    checkout
        .args(crate::git_runner::PRIVATE_INDEX_CONFIG)
        .env("GIT_INDEX_FILE", &index)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .arg("--git-dir")
        .arg(&admin)
        .arg("--work-tree")
        .arg(destination)
        .args(["checkout-index", "--all", "--force", "-u"]);
    run_command(
        &mut checkout,
        "materialize baseline with Git checkout-index",
    )
}

/// True when this platform can clone a whole directory tree in one call.
pub(super) const ROOT_CLONE: bool = cfg!(target_os = "macos");

/// Clone an entire baseline tree with a single `clonefile(2)` call.
///
/// APFS clones a directory hierarchy recursively in one syscall, sharing the
/// same extents as a per-file clone but without walking the tree: 0.20 s vs
/// 2.50 s for a 23k-entry checkout. `destination` must not exist. Linux has no
/// directory-level reflink, so there is no equivalent path there.
#[cfg(target_os = "macos")]
pub(super) fn clone_root(source: &Path, destination: &Path) -> Result<()> {
    clone_file(source, destination).with_context(|| {
        format!(
            "clonefile {} -> {}",
            source.display(),
            destination.display()
        )
    })
}

#[cfg(not(target_os = "macos"))]
pub(super) fn clone_root(source: &Path, destination: &Path) -> Result<()> {
    let _ = (source, destination);
    bail!("directory-level cloning is unavailable on this platform")
}

/// The stat-refreshed index published beside a baseline tree, if the baseline
/// was materialized by a version that writes one.
pub(super) fn baseline_index(baseline_tree: &Path) -> Option<PathBuf> {
    let index = baseline_tree.parent()?.join("index");
    index.is_file().then_some(index)
}

/// Clone `source`'s contents into the existing directory `destination`, file
/// by file. Directories and symlinks are recreated; regular files share their
/// extents with the baseline via reflink clones issued from a small thread
/// pool — each clone is an independent metadata operation, and the serial
/// walk `cp -R` performs is what made this path slow on large trees.
pub(super) fn clone_tree(source: &Path, destination: &Path) -> Result<()> {
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (source, destination);
        bail!("CoW tree cloning is not supported on this platform");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let mut files = Vec::new();
        collect_tree(source, destination, &mut files)
            .with_context(|| format!("replicate baseline tree {}", source.display()))?;
        clone_files(&files)
    }
}

/// Clone one non-directory baseline entry. Symlinks are recreated rather than
/// cloned, matching `clone_tree`'s handling; regular files share extents.
pub(super) fn clone_path(source: &Path, destination: &Path) -> Result<()> {
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (source, destination);
        bail!("CoW cloning is not supported on this platform");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        if fs::symlink_metadata(source)?.file_type().is_symlink() {
            let link = fs::read_link(source)?;
            std::os::unix::fs::symlink(link, destination)?;
            return Ok(());
        }
        clone_file(source, destination)
            .with_context(|| format!("clone {} -> {}", source.display(), destination.display()))
    }
}

/// Recreate directories and symlinks now; queue regular files for cloning.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn collect_tree(
    source: &Path,
    destination: &Path,
    files: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        if kind.is_dir() {
            fs::create_dir(&to)?;
            collect_tree(&from, &to, files)?;
        } else if kind.is_symlink() {
            let link = fs::read_link(&from)?;
            std::os::unix::fs::symlink(link, &to)?;
        } else if kind.is_file() {
            files.push((from, to));
        } else {
            // Baselines come from `git checkout-index`, which only writes
            // files and symlinks; anything else means the cache was tampered
            // with, and a partial clone must not pass for a checkout.
            bail!("unsupported baseline entry: {}", from.display());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn clone_files(jobs: &[(PathBuf, PathBuf)]) -> Result<()> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    if jobs.is_empty() {
        return Ok(());
    }
    let workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(CLONE_WORKERS_MAX)
        .min(jobs.len());
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| loop {
                    if failed.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let Some((from, to)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) else {
                        return Ok(());
                    };
                    if let Err(error) = clone_file(from, to) {
                        failed.store(true, Ordering::Relaxed);
                        return Err(error).with_context(|| {
                            format!("clone {} -> {}", from.display(), to.display())
                        });
                    }
                })
            })
            .collect();
        let mut result = Ok(());
        for handle in handles {
            let outcome = handle.join().expect("clone worker panicked");
            if result.is_ok() {
                result = outcome;
            }
        }
        result
    })
}

/// What a prune did, and what the baseline cache still costs.
///
/// The retained size is the cache's own on-disk footprint. Baselines are the
/// originals every clone shares extents with, so this is the physical price of
/// keeping them — the one disk number about simgit that `du` reports honestly.
pub(super) struct PruneOutcome {
    pub removed: Vec<String>,
    pub retained: Vec<String>,
    pub retained_bytes: u64,
    /// An allocation held the cache lock, so nothing published was dropped.
    pub cache_busy: bool,
}

/// Name prefix of a baseline `prune` has moved out of the cache to delete.
/// Nothing reads from one, so every `prune` finishes deleting any it finds,
/// such as one left behind by a `prune` that was killed mid-deletion.
const DOOMED_PREFIX: &str = ".doomed-";

/// A read-only snapshot of the immutable checkout cache.
pub(super) struct BaselineInventory {
    pub root: PathBuf,
    pub retained: Vec<String>,
    pub retained_bytes: u64,
}

/// Inventory cached baselines without touching their access times or pruning
/// incomplete/old entries.
pub(super) fn baseline_inventory(common_git_dir: &Path) -> Result<BaselineInventory> {
    let root = state_dir(common_git_dir).join("baselines");
    let mut retained = Vec::new();
    let mut retained_bytes = 0;
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BaselineInventory {
                root,
                retained,
                retained_bytes,
            });
        }
        Err(error) => return Err(error).context("read baseline cache"),
    };
    for entry in entries {
        let entry = entry?;
        retained_bytes += baseline_size(&entry.path());
        retained.push(entry.file_name().to_string_lossy().into_owned());
    }
    retained.sort();
    Ok(BaselineInventory {
        root,
        retained,
        retained_bytes,
    })
}

/// Drop cached baselines nothing will ask for again, keeping overlay lowers.
///
/// A published baseline goes when `all` is set, when it has not been used for
/// `BASELINE_MAX_AGE`, or when `reachable` says no ref or worktree reaches its
/// commit: after a rebase and force-push, only an explicit object id could
/// reuse it. Those candidates are chosen without the lock, because deciding
/// reachability runs Git. Then, holding the cache lock exclusively, which no
/// allocation using a baseline can be holding, `protected` is read and every
/// candidate it does not name is renamed out of the cache. Deleting happens
/// after the lock is released, so allocations wait only for those renames.
///
/// When an allocation holds the lock, nothing published is dropped and
/// `cache_busy` is set; with `all`, which promises an emptied cache, that is
/// an error to retry instead. Temporary trees are builds in progress, and go
/// only after `BASELINE_MAX_AGE`, never merely because `all` is set.
pub(super) fn prune_baselines(
    common_git_dir: &Path,
    all: bool,
    protected: &dyn Fn() -> Result<HashSet<PathBuf>>,
    reachable: &dyn Fn(&str) -> Result<bool>,
) -> Result<PruneOutcome> {
    let mut outcome = PruneOutcome {
        removed: Vec::new(),
        retained: Vec::new(),
        retained_bytes: 0,
        cache_busy: false,
    };
    let root = state_dir(common_git_dir).join("baselines");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(outcome),
        Err(error) => return Err(error).context("read baseline cache"),
    };
    let now = SystemTime::now();
    let mut candidates = Vec::new();
    let mut doomed = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let commit = name.split('-').next().unwrap_or(&name);
        let label = if is_object_id(commit) {
            commit.to_owned()
        } else {
            name.clone()
        };
        if name.starts_with(DOOMED_PREFIX) {
            doomed.push(path);
            continue;
        }
        let ready = path.join("ready");
        let used = path.join("last-used");
        let age_source = if used.is_file() {
            &used
        } else if ready.is_file() {
            &ready
        } else {
            &path
        };
        let metadata = match age_source.metadata() {
            Ok(metadata) => metadata,
            // A concurrent prune moved it out of the cache.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("inspect baseline {name}")),
        };
        let old = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= BASELINE_MAX_AGE);
        if name.starts_with('.') {
            if old
                && name
                    .split('.')
                    .nth(2)
                    .and_then(|v| v.parse::<i32>().ok())
                    .is_some_and(|pid| !process_alive(pid))
            {
                doomed.push(path);
                outcome.removed.push(name);
            } else {
                outcome.retained_bytes += baseline_size(&path);
                outcome.retained.push(name);
            }
        } else if all || old || (ready.is_file() && is_object_id(commit) && !reachable(commit)?) {
            candidates.push((label, path));
        } else {
            outcome.retained_bytes += baseline_size(&path);
            outcome.retained.push(label);
        }
    }

    if !candidates.is_empty() {
        let Some(lock) = BaselineCacheLock::try_exclusive(common_git_dir)? else {
            if all {
                bail!(
                    "the baseline cache is in use by an allocation; \
                     retry `simgit prune --all` once it finishes"
                );
            }
            outcome.cache_busy = true;
            for (name, path) in candidates {
                outcome.retained_bytes += baseline_size(&path);
                outcome.retained.push(name);
            }
            return finish_pruning(outcome, doomed);
        };
        // Read only now: an overlay that finished mounting before the lock
        // was taken has written the marker naming its lower by this point.
        let protected = protected()?;
        for (name, path) in candidates {
            if protected.contains(&path.join("tree")) {
                outcome.retained_bytes += baseline_size(&path);
                outcome.retained.push(name);
                continue;
            }
            let destination = root.join(format!("{DOOMED_PREFIX}{name}-{}", Uuid::new_v4()));
            match fs::rename(&path, &destination) {
                Ok(()) => {
                    doomed.push(destination);
                    outcome.removed.push(name);
                }
                // A concurrent prune moved it first.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("drop baseline {name}"));
                }
            }
        }
        drop(lock);
    }
    finish_pruning(outcome, doomed)
}

/// Delete what pruning moved out of the cache. A concurrent prune may be
/// deleting the same entries, so anything already gone is fine.
fn finish_pruning(outcome: PruneOutcome, doomed: Vec<PathBuf>) -> Result<PruneOutcome> {
    for path in doomed {
        let removed = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        match removed {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("delete {}", path.display()));
            }
        }
    }
    Ok(outcome)
}

/// True for a full SHA-1 or SHA-256 object id: the only names `ensure_baseline`
/// publishes, and the only ones safe to hand to Git as a commit.
fn is_object_id(name: &str) -> bool {
    matches!(name.len(), 40 | 64) && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The disk a cached baseline takes: the size recorded when it was published,
/// or, for one published before sizes were recorded or still being built, a
/// walk of its files.
fn baseline_size(path: &Path) -> u64 {
    fs::read_to_string(path.join("size"))
        .ok()
        .and_then(|recorded| recorded.trim().parse().ok())
        .unwrap_or_else(|| tree_size(path))
}

/// Bytes allocated under `path`, skipping anything unreadable.
fn tree_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        total += if metadata.is_dir() {
            tree_size(&entry.path())
        } else {
            metadata.blocks() * 512
        };
    }
    total
}

fn touch(path: &Path) -> Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?
        .set_modified(SystemTime::now())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::worktree::repo::{discover_repo, resolve_commit, state_dir};
    use crate::commands::worktree::test_support::Fixture;
    use anyhow::Result;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};

    #[test]
    fn checkout_recipe_changes_key_and_deep_check_detects_corruption() -> Result<()> {
        let f = Fixture::new()?;
        let repo = discover_repo(&f.repo)?;
        let commit = resolve_commit(&repo, "HEAD")?;
        let before = ensure_baseline(&repo, &commit)?.tree;
        super::super::repo::run_git_at(&f.repo, ["config", "core.autocrlf", "true"])?;
        let after = ensure_baseline(&repo, &commit)?.tree;
        assert_ne!(before, after);
        assert_eq!(fs::read(after.join("file.txt"))?, b"content\r\n");
        let key = after
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        verify_source(&repo.common_git_dir, key)?;
        fs::write(after.join("file.txt"), b"damaged")?;
        assert!(verify_source(&repo.common_git_dir, key).is_err());
        Ok(())
    }

    #[test]
    fn concurrent_baseline_creation_publishes_one_complete_tree() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let commit = resolve_commit(&repo, "HEAD")?;
        let barrier = Arc::new(Barrier::new(6));
        let mut handles = Vec::new();
        for _ in 0..6 {
            let repo_path = fixture.repo.clone();
            let commit = commit.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || -> Result<PathBuf> {
                let repo = discover_repo(&repo_path)?;
                barrier.wait();
                ensure_baseline(&repo, &commit).map(|baseline| baseline.tree)
            }));
        }
        let paths = handles
            .into_iter()
            .map(|handle| handle.join().expect("baseline thread"))
            .collect::<Result<Vec<_>>>()?;
        assert!(paths.windows(2).all(|pair| pair[0] == pair[1]));
        assert_eq!(fs::read_to_string(paths[0].join("file.txt"))?, "content\n");
        Ok(())
    }

    #[test]
    fn incomplete_published_baseline_is_not_deleted_implicitly() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let commit = resolve_commit(&repo, "HEAD")?;
        let incomplete = state_dir(&repo.common_git_dir)
            .join("baselines")
            .join(recipe_key(&repo, &commit)?);
        fs::create_dir_all(&incomplete)?;
        fs::write(incomplete.join("sentinel"), "do not delete")?;
        assert!(ensure_baseline(&repo, &commit).is_err());
        assert!(incomplete.join("sentinel").is_file());
        Ok(())
    }

    #[test]
    fn required_reflink_backend_is_available() -> Result<()> {
        if std::env::var_os("SIMGIT_REQUIRE_REFLINK").is_none() {
            return Ok(());
        }
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        assert!(
            clone_supported(&repo.common_git_dir, &fixture.root)?,
            "SIMGIT_REQUIRE_REFLINK=1 but the test filesystem rejected reflink cloning"
        );
        Ok(())
    }
}
