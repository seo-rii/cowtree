use super::registry::{admin_head, AdminHead};
use super::repo::{canonical_path, state_dir};
use super::RepoContext;
use anyhow::{bail, Context, Result};
use serde_json::json;
use std::fs;
#[cfg(test)]
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use uuid::Uuid;

const OVERLAY_MARKER: &str = "simgit-overlay";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct State {
    pub(super) overlay_dir: PathBuf,
    pub(super) lower: Option<PathBuf>,
    pub(super) dependencies: Option<PathBuf>,
}

fn helper_available() -> bool {
    cfg!(target_os = "linux")
        && Path::new("/dev/fuse").exists()
        && std::env::var_os("PATH")
            .map(|paths| {
                std::env::split_paths(&paths).any(|dir| dir.join("fuse-overlayfs").is_file())
            })
            .unwrap_or(false)
}

pub(super) fn representable(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|s| !s.contains([',', ':', '\\', '\n', '\r']))
}

pub(super) fn probe(common: &Path, destination: &Path) -> Result<bool> {
    if !helper_available() || !representable(common) || !representable(destination) {
        return Ok(false);
    }
    let cache = probe_cache(common, destination, true)?;
    if let Some(usable) = cached_probe(&cache) {
        return Ok(usable);
    }
    let id = Uuid::new_v4().to_string();
    let layers = root(common).join(format!(".probe-{id}"));
    let view = destination.join(format!(".cowtree-probe-{id}"));
    fs::create_dir_all(&layers)?;
    let lower = layers.join("lower");
    let upper = layers.join("upper");
    let work = layers.join("work");
    for path in [&lower, &upper, &work, &view] {
        fs::create_dir(path)?;
    }
    fs::write(lower.join("check"), &id)?;
    crate::journal::write(
        &layers.join("probe-intent"),
        view.as_os_str().as_encoded_bytes(),
    )?;
    let mounted = mount(&lower, None, &upper, &work, &view);
    let unavailable = mounted.as_ref().is_err_and(|e| e.is::<Unavailable>());
    let identity = observation(&view)?;
    let mut failure = None;
    let usable = if let Some(ident) = identity {
        if !is_overlay(&ident) || fs::read_to_string(view.join("check")).ok().as_ref() != Some(&id)
        {
            bail!("CWT_MOUNT_FOREIGN: {} retained", view.display());
        }
        let result = (|| -> Result<bool> {
            mounted?;
            fs::write(view.join("check"), b"copy-up")?;
            fs::rename(view.join("check"), view.join("renamed"))?;
            Ok(fs::read(lower.join("check"))? == id.as_bytes()
                && fs::read(view.join("renamed"))? == b"copy-up")
        })();
        unmount_observed(&view, &ident)?;
        result?
    } else {
        if !unavailable {
            failure = mounted.err();
        }
        false
    };
    fs::remove_dir(&view)?;
    fs::remove_dir_all(layers)?;
    if let Some(error) = failure {
        return Err(error);
    }
    if usable || unavailable {
        save_probe(&cache, usable)?;
    }
    Ok(usable)
}

/// Cache definitive unsupported/denied probes for these volumes, helper
/// identities, user namespace and boot. A changed policy invalidates the key.
pub(super) fn cached_probe(cache: &Path) -> Option<bool> {
    let stamp = cache.symlink_metadata().ok()?;
    if !stamp.is_file() || stamp.modified().ok()?.elapsed().ok()?.as_secs() > 900 {
        return None;
    }
    match fs::read(cache).ok()?.as_slice() {
        b"supported" => Some(true),
        b"unsupported" => Some(false),
        _ => None,
    }
}

pub(super) fn save_probe(path: &Path, usable: bool) -> Result<()> {
    crate::journal::write(path, if usable { b"supported" } else { b"unsupported" })
}

pub(super) fn probe_cache(common: &Path, destination: &Path, fuse: bool) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"probe-v2");
    hash.update([fuse as u8]);
    #[cfg(target_os = "linux")]
    {
        hash.update(serde_json::to_vec(&namespace_stamp()?)?);
        let mounts = fs::read("/proc/self/mountinfo")?;
        for target in [destination, common] {
            let mut longest = 0;
            let mut effective = None;
            for line in mounts.split(|&b| b == b'\n') {
                if let Some(raw) = line
                    .split(|&b| b == b' ')
                    .nth(4)
                    .and_then(|b| std::str::from_utf8(b).ok())
                {
                    let path = decode_mount_path(raw);
                    if target.starts_with(&path) && raw.len() >= longest {
                        longest = raw.len();
                        effective = Some(line);
                    }
                }
            }
            if let Some(line) = effective {
                hash.update(line)
            }
        }
    }
    for path in [common, destination]
        .into_iter()
        .chain(fuse.then_some(Path::new("/dev/fuse")))
    {
        hash.update(path.as_os_str().as_encoded_bytes());
        let meta = path.metadata()?;
        hash.update(meta.dev().to_be_bytes());
        hash.update(meta.mode().to_be_bytes());
        hash.update(meta.uid().to_be_bytes());
        hash.update(meta.gid().to_be_bytes());
    }
    #[cfg(target_os = "linux")]
    {
        hash.update(
            fs::read_link("/proc/self/ns/user")?
                .as_os_str()
                .as_encoded_bytes(),
        );
        for row in fs::read_to_string("/proc/self/status")?
            .lines()
            .filter(|l| {
                [
                    "Uid:",
                    "Gid:",
                    "Groups:",
                    "CapEff:",
                    "NoNewPrivs:",
                    "Seccomp:",
                ]
                .iter()
                .any(|k| l.starts_with(k))
            })
        {
            hash.update(row.as_bytes());
        }
    }
    for tool in ["fuse-overlayfs", "fusermount3", "fusermount"]
        .into_iter()
        .filter(|_| fuse)
    {
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            if let Ok(m) = dir.join(tool).metadata() {
                hash.update(m.dev().to_be_bytes());
                hash.update(m.ino().to_be_bytes());
                hash.update(m.ctime().to_be_bytes());
                hash.update(m.ctime_nsec().to_be_bytes());
                break;
            }
        }
    }
    Ok(state_dir(common)
        .join("probe-results")
        .join(crate::journal::hex(&hash.finalize())))
}

#[derive(Debug)]
struct Unavailable(String);
impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Unavailable {}

pub(super) fn root(common_git_dir: &Path) -> PathBuf {
    state_dir(common_git_dir).join("overlays")
}

fn mount(
    lower: &Path,
    dependencies: Option<&Path>,
    upper: &Path,
    work: &Path,
    mountpoint: &Path,
) -> Result<()> {
    anyhow::ensure!(
        [lower, upper, work, mountpoint]
            .into_iter()
            .all(representable),
        "unsupported overlay option path"
    );
    let layers = match dependencies {
        None => lower.display().to_string(),
        Some(deps) => {
            anyhow::ensure!(representable(deps), "unsupported dependency store path");
            format!("{}:{}", deps.display(), lower.display())
        }
    };
    let opts = format!(
        "lowerdir={},upperdir={},workdir={}",
        layers,
        upper.display(),
        work.display()
    );
    let mut command = Command::new("fuse-overlayfs");
    command.arg("-o").arg(opts).arg(mountpoint);
    let result = command.output().context("execute fuse-overlayfs")?;
    if result.status.success() {
        return Ok(());
    }
    let error = String::from_utf8_lossy(&result.stderr);
    if [
        "Operation not permitted",
        "Permission denied",
        "Operation not supported",
        "No such device",
    ]
    .iter()
    .any(|msg| error.contains(msg))
    {
        return Err(Unavailable(error.trim().to_owned()).into());
    }
    bail!("mount fuse-overlayfs overlay: {}", error.trim())
}

/// Refuse teardown until the mount table confirms the overlay is detached.
fn unmount_observed(mountpoint: &Path, identity: &serde_json::Value) -> Result<()> {
    for tool in ["fusermount3", "fusermount", "umount"] {
        let current = observation(mountpoint)?;
        if current.is_none() {
            return Ok(());
        }
        anyhow::ensure!(
            current.as_ref() == Some(identity) && is_overlay(identity),
            "CWT_MOUNT_FOREIGN: {}",
            mountpoint.display()
        );
        let mut command = Command::new(tool);
        if tool != "umount" {
            command.arg("-u");
        }
        let _ = command
            .arg("--")
            .arg(mountpoint)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    anyhow::ensure!(
        observation(mountpoint)?.is_none(),
        "could not unmount {}; files and overlay state retained",
        mountpoint.display()
    );
    Ok(())
}

pub(super) fn write_marker(admin: &Path, state: &State) -> Result<()> {
    let value = json!({
        "overlay_dir": state.overlay_dir.display().to_string(),
        "lower": state.lower.as_ref().map(|path| path.display().to_string()),
        "dependencies": state.dependencies.as_ref().map(|path| path.display().to_string()),
    });
    crate::journal::write(&admin.join(OVERLAY_MARKER), &serde_json::to_vec(&value)?)
        .context("write overlay marker")
}

pub(super) fn state(repo: &RepoContext, worktree: &Path) -> Option<State> {
    let admin = admin_dir(repo, worktree)?;
    read_state(&admin)
}

pub(super) fn read_state(admin: &Path) -> Option<State> {
    let content = fs::read_to_string(admin.join(OVERLAY_MARKER)).ok()?;
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
        let overlay_dir = PathBuf::from(value.get("overlay_dir")?.as_str()?);
        let lower = value
            .get("lower")
            .and_then(|value| value.as_str())
            .map(PathBuf::from);
        let dependencies = match value.get("dependencies") {
            None | Some(serde_json::Value::Null) => None,
            Some(path) => Some(PathBuf::from(path.as_str()?)),
        };
        return Some(State {
            overlay_dir,
            lower,
            dependencies,
        });
    }

    // Backward compatibility for v0.1.2 markers, which stored only the state
    // directory. They can be cleaned up but cannot be remounted automatically.
    let trimmed = content.trim();
    (!trimmed.is_empty()).then(|| State {
        overlay_dir: PathBuf::from(trimmed),
        lower: None,
        dependencies: None,
    })
}

/// Enumerate overlay registrations directly from Git's common admin directory.
/// Unlike `git worktree list`, this retains entries whose mountpoint currently
/// lacks its `.git` file after a reboot or manual unmount.
pub(super) fn registrations(repo: &RepoContext) -> Vec<(PathBuf, State)> {
    let mut registrations = Vec::new();
    let Ok(entries) = fs::read_dir(repo.common_git_dir.join("worktrees")) else {
        return registrations;
    };
    for entry in entries.flatten() {
        let admin = entry.path();
        let Some(state) = read_state(&admin) else {
            continue;
        };
        let Ok(gitdir) = fs::read_to_string(admin.join("gitdir")) else {
            continue;
        };
        if let Some(worktree) = resolve_gitdir(&admin, &gitdir).parent() {
            registrations.push((worktree.to_path_buf(), state));
        }
    }
    registrations
}

pub(super) fn worktree_for_branch(repo: &RepoContext, branch: &str) -> Option<PathBuf> {
    let wanted = format!("refs/heads/{branch}");
    let entries = fs::read_dir(repo.common_git_dir.join("worktrees")).ok()?;
    for entry in entries.flatten() {
        let admin = entry.path();
        if read_state(&admin).is_none() {
            continue;
        }
        if !matches!(admin_head(repo, &admin), Ok(AdminHead::Branch(head)) if head == wanted) {
            continue;
        }
        let Ok(gitdir) = fs::read_to_string(admin.join("gitdir")) else {
            continue;
        };
        if let Some(worktree) = resolve_gitdir(&admin, &gitdir).parent() {
            return Some(worktree.to_path_buf());
        }
    }
    None
}

pub(super) fn branch(repo: &RepoContext, worktree: &Path) -> Option<String> {
    let admin = admin_dir(repo, worktree)?;
    match admin_head(repo, &admin) {
        Ok(AdminHead::Branch(head)) => Some(head),
        _ => None,
    }
}

pub(super) fn admin_dir(repo: &RepoContext, worktree: &Path) -> Option<PathBuf> {
    // Without its `.git`, git walks up from `worktree` and answers for whatever
    // repository encloses it; only the registry knows this worktree then.
    let registrations = repo.common_git_dir.join("worktrees");
    let worktree = canonical_path(worktree);
    for entry in fs::read_dir(registrations).ok()?.flatten() {
        let Ok(gitdir) = fs::read_to_string(entry.path().join("gitdir")) else {
            continue;
        };
        if resolve_gitdir(&entry.path(), &gitdir).parent() == Some(worktree.as_path()) {
            return Some(entry.path());
        }
    }
    None
}

/// The git dir a worktree's own `.git` names, as Git reads it: a directory
/// is the git dir itself, and a file says `gitdir: <path>`, relative to the
/// worktree when Git wrote it so. `None` when there is none to find, or it
/// names nothing. Reading it costs no `git`, which every command used to
/// spawn several times to learn this.
pub(super) fn live_git_dir(worktree: &Path) -> Option<PathBuf> {
    let dot_git = worktree.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let recorded = fs::read_to_string(&dot_git).ok()?;
        let named = recorded.lines().next()?.strip_prefix("gitdir: ")?.trim();
        worktree.join(named)
    };
    git_dir.is_dir().then(|| canonical_path(&git_dir))
}

/// The `.git` path an admin dir's `gitdir` file records, in canonical form,
/// as Git compares it. Git writes it relative to the admin dir under
/// `worktree.useRelativePaths`.
pub(super) fn resolve_gitdir(admin: &Path, recorded: &str) -> PathBuf {
    canonical_path(&admin.join(recorded.trim()))
}

#[cfg(target_os = "linux")]
fn observation(worktree: &Path) -> Result<Option<serde_json::Value>> {
    let mounts = fs::read("/proc/self/mountinfo")?;
    let mut found = None;
    for line in mounts.split(|&b| b == b'\n') {
        let fields: Vec<_> = line.split(|&b| b == b' ').collect();
        let Some(path) = fields.get(4).and_then(|v| std::str::from_utf8(v).ok()) else {
            continue;
        };
        if decode_mount_path(path) != worktree {
            continue;
        }
        let sep = fields
            .iter()
            .position(|v| *v == b"-")
            .context("bad mount record")?;
        anyhow::ensure!(
            found.is_none(),
            "CWT_MOUNT_FOREIGN: stacked mounts on {}",
            worktree.display()
        );
        found = Some(json!({
            "boot":fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim(),
            "namespace":fs::read_link("/proc/self/ns/mnt")?.to_str(),
            "id": std::str::from_utf8(fields[0])?,
            "device":std::str::from_utf8(fields[2])?,
            "root":std::str::from_utf8(fields[3])?,
            "type":std::str::from_utf8(fields.get(sep+1).context("missing mount type")?)?,
            "source":std::str::from_utf8(fields.get(sep+2).context("missing mount source")?)?,
        }));
    }
    Ok(found)
}

#[cfg(not(target_os = "linux"))]
fn observation(_: &Path) -> Result<Option<serde_json::Value>> {
    Ok(None)
}

fn is_overlay(id: &serde_json::Value) -> bool {
    id["root"] == "/"
        && matches!(id["type"].as_str(), Some("fuse.fuse-overlayfs" | "fuse"))
        && matches!(id["source"].as_str(), Some("fuse-overlayfs" | "overlay"))
}

#[cfg(target_os = "linux")]
fn decode_mount_path(encoded: &str) -> PathBuf {
    PathBuf::from(
        encoded
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\"),
    )
}

pub(super) fn unavailable(error: &anyhow::Error) -> bool {
    error.is::<Unavailable>()
}

fn checked_state(common: &Path, worktree: &Path) -> Result<(PathBuf, State)> {
    let repo = RepoContext {
        git: crate::git_runner::GitRunner::locate()?,
        top_level: worktree.to_owned(),
        common_git_dir: common.to_owned(),
        main_worktree: common.to_owned(),
        superproject: None,
    };
    let admin =
        admin_dir(&repo, worktree).context("CWT_RECOVERY_REQUIRED: Git registration missing")?;
    let state =
        read_state(&admin).context("CWT_RECOVERY_REQUIRED: overlay marker missing or invalid")?;
    let layers = &state.overlay_dir;
    anyhow::ensure!(
        layers.parent() == Some(root(common).as_path()) && layers.canonicalize()? == *layers,
        "CWT_RECOVERY_REQUIRED: invalid overlay layer directory {}",
        layers.display()
    );
    for name in ["upper", "work"] {
        let layer = layers.join(name);
        anyhow::ensure!(
            layer.is_dir() && layer.canonicalize()? == layer,
            "invalid overlay layer {}",
            layer.display()
        );
    }
    let lower = state
        .lower
        .as_deref()
        .context("CWT_RECOVERY_REQUIRED: unknown lower")?;
    anyhow::ensure!(
        lower.parent().and_then(Path::parent)
            == Some(state_dir(common).join("baselines").as_path())
            && lower.file_name() == Some("tree".as_ref())
            && lower.is_dir()
            && lower.canonicalize()? == lower,
        "CWT_RECOVERY_REQUIRED: missing or unexpected source snapshot {}",
        lower.display()
    );
    check_dependency_pin(common, &admin, &state)?;
    Ok((admin, state))
}

fn check_dependency_pin(common: &Path, admin: &Path, state: &State) -> Result<()> {
    let Some(deps) = &state.dependencies else {
        return Ok(());
    };
    let snapshot = deps.parent().context("missing dependency snapshot")?;
    let key = snapshot
        .file_name()
        .and_then(|v| v.to_str())
        .context("invalid dependency key")?;
    let workspace = fs::read_to_string(admin.join("cowtree-id"))?;
    crate::journal::checked_uuid(&workspace)?;
    anyhow::ensure!(
        key.len() == 64
            && key
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            && snapshot.parent() == Some(common.join("cowtree/snapshots/deps").as_path())
            && deps.file_name() == Some("tree".as_ref())
            && deps.is_dir()
            && deps.canonicalize()? == *deps
            && snapshot
                .join("pins")
                .join(&workspace)
                .symlink_metadata()?
                .is_file(),
        "CWT_RECOVERY_REQUIRED: invalid or unpinned dependency lower {}",
        deps.display()
    );
    let seal: serde_json::Value = crate::journal::read(&snapshot.join("seal.json"))?;
    anyhow::ensure!(
        seal["schema"] == 1 && seal["key"] == key && seal["digest"].is_string(),
        "invalid dependency seal"
    );
    let marker = admin.join("cowtree-dependency-lower");
    if marker.try_exists()? {
        anyhow::ensure!(
            fs::read(marker)? == key.as_bytes(),
            "dependency lower key changed"
        );
    }
    Ok(())
}

/// At common directory nodes overlay merges both directory entries. Any other
/// collision masks a tracked node. Never follow either tree's symlink to descend.
fn check_collisions(source: &Path, deps: &Path) -> Result<()> {
    for child in fs::read_dir(deps)? {
        let child = child?;
        let name = child.file_name();
        anyhow::ensure!(
            name != ".git" && !name.as_encoded_bytes().starts_with(b".wh."),
            "reserved dependency entry"
        );
        let tracked = source.join(&name);
        match fs::symlink_metadata(&tracked) {
            Ok(meta) if meta.is_dir() && child.file_type()?.is_dir() => {
                check_collisions(&tracked, &child.path())?
            }
            Ok(_) => bail!(
                "dependency lower would cover tracked path {}",
                tracked.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn guard(state: &State) -> Vec<u8> {
    format!(
        "gitdir: cowtree-offline-{}\n",
        state
            .overlay_dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
    )
    .into_bytes()
}

pub(crate) fn registered_upper(common: &Path, target: &Path) -> Result<PathBuf> {
    Ok(checked_state(common, target)?.1.overlay_dir.join("upper"))
}

fn check_offline(state: &State, target: &Path) -> Result<()> {
    if let Ok(data) = fs::read(state.overlay_dir.join("namespace")) {
        let current = namespace_stamp()?;
        // After reboot the old mount is gone. A different namespace in this
        // boot may still have our layers mounted, even if this one does not.
        let saved: serde_json::Value = serde_json::from_slice(&data)?;
        anyhow::ensure!(
            saved["boot"] != current["boot"] || saved == current,
            "CWT_RECOVERY_REQUIRED: different mount namespace"
        );
    }
    let entries = fs::read_dir(target)?.collect::<std::io::Result<Vec<_>>>()?;
    anyhow::ensure!(
        entries.is_empty()
            || (entries.len() == 1
                && entries[0].file_name() == ".git"
                && entries[0].file_type()?.is_file()
                && fs::read(target.join(".git"))? == guard(state)),
        "CWT_RECOVERY_REQUIRED: files present in offline mountpoint {}",
        target.display()
    );
    Ok(())
}

fn namespace_stamp() -> Result<serde_json::Value> {
    Ok(
        json!({"boot":fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim(),
        "namespace":fs::read_link("/proc/self/ns/mnt")?.to_str()}),
    )
}

pub(super) fn activate(admin: &Path, target: &Path, state: &State) -> Result<()> {
    let upper = state.overlay_dir.join("upper");
    let work = state.overlay_dir.join("work");
    let lower = state.lower.as_ref().context("overlay has no lower")?;
    let link = upper.join(".git");
    let expected = fs::read(&link)?;
    let gitdir = live_git_dir_from_pointer(target, &expected);
    anyhow::ensure!(
        gitdir.as_deref() == Some(admin),
        "CWT_RECOVERY_REQUIRED: wrong upper gitfile"
    );
    check_offline(state, target)?;
    anyhow::ensure!(
        observation(target)?.is_none(),
        "CWT_MOUNT_FOREIGN: {}",
        target.display()
    );
    crate::journal::write(
        &state.overlay_dir.join("namespace"),
        &serde_json::to_vec(&namespace_stamp()?)?,
    )?;
    mount(lower, state.dependencies.as_deref(), &upper, &work, target)?;
    let id = observation(target)?.context("mount request returned without a mount")?;
    anyhow::ensure!(
        is_overlay(&id) && fs::read(target.join(".git"))? == expected,
        "CWT_MOUNT_FOREIGN: {}",
        target.display()
    );
    crate::journal::write(
        &state.overlay_dir.join("mount.json"),
        &serde_json::to_vec(&id)?,
    )?;
    Ok(())
}

fn live_git_dir_from_pointer(target: &Path, content: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let raw = content
        .strip_suffix(b"\n")
        .unwrap_or(content)
        .strip_prefix(b"gitdir: ")?;
    target
        .join(std::ffi::OsStr::from_bytes(raw))
        .canonicalize()
        .ok()
}

pub(super) fn stage_gitlink(target: &Path, admin: &Path, state: &State) -> Result<()> {
    if let Some(deps) = &state.dependencies {
        let common = admin
            .parent()
            .and_then(Path::parent)
            .context("missing common directory")?;
        check_dependency_pin(common, admin, state)?;
        check_collisions(
            state.lower.as_deref().context("missing source lower")?,
            deps,
        )?;
        let key = deps
            .parent()
            .and_then(Path::file_name)
            .context("invalid dependency key")?;
        crate::journal::write(
            &admin.join("cowtree-dependency-lower"),
            key.as_encoded_bytes(),
        )?;
    }
    let pointer = target.join(".git");
    let bytes = fs::read(&pointer)?;
    // Both a surviving admin marker and the store-side pin precede covering
    // the mountpoint. A crash at any subsequent step keeps the exact lower.
    write_marker(admin, state)?;
    write_marker(&state.overlay_dir, state)?;
    crate::journal::write(&state.overlay_dir.join("upper/.git"), &bytes)?;
    crate::journal::write(&pointer, &guard(state))?;
    Ok(())
}

fn owned_id(target: &Path, state: &State) -> Result<Option<serde_json::Value>> {
    let Some(id) = observation(target)? else {
        return Ok(None);
    };
    let recorded = fs::read(state.overlay_dir.join("mount.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    anyhow::ensure!(
        is_overlay(&id) && Some(&id) == recorded.as_ref(),
        "CWT_MOUNT_FOREIGN: unverified mount at {}",
        target.display()
    );
    match fs::read(target.join(".git")) {
        Ok(pointer) if pointer == fs::read(state.overlay_dir.join("upper/.git"))? => (),
        Err(error) if error.raw_os_error() == Some(107) => (),
        _ => bail!(
            "CWT_MOUNT_FOREIGN: missing overlay gitfile at {}",
            target.display()
        ),
    }
    Ok(Some(id))
}

/// A read-only check under a shared lease. Recovery must first acquire the
/// exclusive lifecycle lock, because it can detach a disconnected FUSE mount.
pub(crate) fn healthy_registered(common: &Path, target: &Path) -> Result<bool> {
    let (admin, state) = checked_state(common, target)?;
    if owned_id(target, &state)?.is_none() {
        return Ok(false);
    }
    Ok(live_git_dir(target).as_ref() == Some(&admin))
}

pub(crate) fn repair_registered(common: &Path, target: &Path) -> Result<bool> {
    let (admin, state) = checked_state(common, target)?;
    if let Some(id) = owned_id(target, &state)? {
        if live_git_dir(target).as_ref() == Some(&admin) {
            return Ok(false);
        }
        // A changed gitfile is user data. Only disconnect a verified dead FUSE mount.
        match fs::read(target.join(".git")) {
            Err(error) if error.raw_os_error() == Some(107) => unmount_observed(target, &id)?,
            _ => bail!(
                "CWT_RECOVERY_REQUIRED: expected Git link missing at {}",
                target.display()
            ),
        }
    }
    check_offline(&state, target)?;
    wait_for_detach(&state)?;
    activate(&admin, target, &state)?;
    Ok(true)
}

// A FUSE connection belongs to the superblock. The last unmount in one
// namespace need not release it. fusectl exposes the connection for as long
// as any inherited mount can continue to serve writes to this upper.
#[cfg(target_os = "linux")]
fn connection_live(id: &serde_json::Value) -> Result<bool> {
    if id["boot"].as_str() != Some(fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim()) {
        return Ok(false);
    }
    let device: u32 = id["device"]
        .as_str()
        .and_then(|s| s.strip_prefix("0:"))
        .context("missing FUSE device identity")?
        .parse()?;
    let root = Path::new("/sys/fs/fuse/connections");
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the argument is NUL-terminated and statfs initializes stat on success.
    let status = unsafe { libc::statfs(c"/sys/fs/fuse/connections".as_ptr(), stat.as_mut_ptr()) };
    anyhow::ensure!(
        status == 0 && unsafe { stat.assume_init() }.f_type == 0x65735543,
        "CWT_RECOVERY_REQUIRED: mount fusectl at /sys/fs/fuse/connections to verify that all workspace mounts are closed"
    );
    Ok(root.join(device.to_string()).try_exists()?)
}

#[cfg(not(target_os = "linux"))]
fn connection_live(_: &serde_json::Value) -> Result<bool> {
    bail!("overlay connection inspection requires Linux")
}

fn wait_for_detach(state: &State) -> Result<()> {
    let previous = match fs::read(state.overlay_dir.join("mount.json")) {
        Ok(data) => serde_json::from_slice(&data)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for _ in 0..10 {
        if !connection_live(&previous)? {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    anyhow::ensure!(
        !connection_live(&previous)?,
        "CWT_WORKSPACE_BUSY: FUSE connection still active in a different mount namespace or held by another mount; close that workspace view and retry"
    );
    Ok(())
}

// An archived registration no longer has a discoverable linked worktree.
// Verify the two persisted layer markers before guarding its physical upper.
pub(crate) fn retained_upper(common: &Path, admin: &Path) -> Result<Option<PathBuf>> {
    let state =
        read_state(admin).context("CWT_RECOVERY_REQUIRED invalid retained overlay marker")?;
    let layers = &state.overlay_dir;
    anyhow::ensure!(
        layers.parent() == Some(root(common).as_path()),
        "unexpected retained layers"
    );
    let upper = layers.join("upper");
    if !upper.try_exists()? {
        return Ok(None);
    }
    anyhow::ensure!(
        upper.canonicalize()? == upper
            && fs::read(layers.join(OVERLAY_MARKER))? == fs::read(admin.join(OVERLAY_MARKER))?,
        "CWT_RECOVERY_REQUIRED retained overlay identity changed"
    );
    wait_for_detach(&state)?;
    Ok(Some(upper))
}

/// Recover the original view after a retirement or conversion was interrupted
/// before publishing the replacement. Only rewrite our own previously restored
/// gitfile in a directory otherwise completely empty.
pub(crate) fn restore_deactivated(common: &Path, target: &Path) -> Result<()> {
    let (admin, state) = checked_state(common, target)?;
    if owned_id(target, &state)?.is_none() {
        wait_for_detach(&state)?;
        let expected = fs::read(state.overlay_dir.join("upper/.git"))?;
        let path = target.join(".git");
        let mut entries = fs::read_dir(target)?;
        if let Some(first) = entries.next().transpose()? {
            if first.file_name() == ".git"
                && first.file_type()?.is_file()
                && entries.next().transpose()?.is_none()
                && fs::read(&path)? == expected
            {
                anyhow::ensure!(
                    live_git_dir_from_pointer(target, &expected).as_ref() == Some(&admin),
                    "registration changed"
                );
                crate::journal::write(&path, &guard(&state))?;
            }
        }
    }
    repair_registered(common, target)?;
    Ok(())
}

/// Strictly detach the owned mount and restore the Git link. Keep the upper
/// and store-side pin as recoverable evidence of writes racing with removal.
pub(crate) fn deactivate_registered(common: &Path, target: &Path) -> Result<()> {
    let (_, state) = checked_state(common, target)?;
    if let Some(id) = owned_id(target, &state)? {
        anyhow::ensure!(
            connection_live(&id)?,
            "CWT_RECOVERY_REQUIRED: cannot observe the workspace FUSE connection before unmount"
        );
        unmount_observed(target, &id)?;
    }
    check_offline(&state, target)?;
    wait_for_detach(&state)?;
    crate::journal::write(
        &target.join(".git"),
        &fs::read(state.overlay_dir.join("upper/.git"))?,
    )?;
    eprintln!("Retained overlay data at {}", state.overlay_dir.display());
    Ok(())
}

/// Roll back only the preparatory files created by a denied mount. The Git
/// registration and chosen branch survive the switch to a native checkout.
pub(super) fn undo_unmounted_intent(
    common: &Path,
    target: &Path,
    expected_head: &str,
) -> Result<()> {
    let (admin, state) = checked_state(common, target)?;
    anyhow::ensure!(
        observation(target)?.is_none() && !state.overlay_dir.join("mount.json").try_exists()?,
        "CWT_RECOVERY_REQUIRED: uncertain mount attempt"
    );
    check_offline(&state, target)?;
    let upper = state.overlay_dir.join("upper");
    let entries = fs::read_dir(&upper)?.collect::<std::io::Result<Vec<_>>>()?;
    anyhow::ensure!(
        entries.len() == 1
            && entries[0].file_name() == ".git"
            && !admin.join("index").try_exists()?,
        "CWT_RECOVERY_REQUIRED: unexpected files after mount failure"
    );
    let link = fs::read(upper.join(".git"))?;
    anyhow::ensure!(
        live_git_dir_from_pointer(target, &link).as_deref() == Some(&admin),
        "invalid Git link after failed mount"
    );
    crate::journal::write(&target.join(".git"), &link)?;
    let head = super::repo::git_path_output(target, ["rev-parse", "HEAD"])?;
    anyhow::ensure!(head == expected_head, "CWT_RECOVERY_REQUIRED: HEAD changed");
    if state.dependencies.is_some() {
        fs::remove_file(admin.join("cowtree-dependency-lower"))?;
    }
    fs::remove_file(admin.join(OVERLAY_MARKER))?;
    fs::File::open(&admin)?.sync_all()?;
    // The layer pin remains a recovery copy even if final checkout now fails.
    Ok(())
}

pub(super) fn repair(repo: &RepoContext, worktree: &Path) -> Result<bool> {
    if state(repo, worktree).is_none() {
        return Ok(false);
    }
    repair_registered(&repo.common_git_dir, worktree)
}

/// Compare the two views exactly without allocating for the size of each edit.
/// `run` checks this on every overlay reuse, even for large upperdir files.
#[cfg(test)]
fn files_match(upper: &Path, view: &Path) -> std::io::Result<bool> {
    let mut expected = fs::File::open(upper)?;
    let mut actual = fs::File::open(view)?;
    let mut expected_bytes = [0_u8; 16 * 1024];
    let mut actual_bytes = [0_u8; 16 * 1024];
    loop {
        let size = expected.read(&mut expected_bytes)?;
        if size == 0 {
            return Ok(actual.read(&mut actual_bytes[..1])? == 0);
        }
        actual.read_exact(&mut actual_bytes[..size])?;
        if expected_bytes[..size] != actual_bytes[..size] {
            return Ok(false);
        }
    }
}

/// A FUSE mount can remain listed after its userspace connection is gone. A
/// healthy overlay must expose every normal upperdir entry through the merged
/// view. Overlay whiteout/special entries are intentionally ignored here.
#[cfg(test)]
pub(super) fn upper_visible(upper: &Path, view: &Path) -> bool {
    let Ok(entries) = fs::read_dir(upper) else {
        return false;
    };
    for entry in entries.flatten() {
        let upper_path = entry.path();
        let view_path = view.join(entry.file_name());
        let Ok(kind) = entry.file_type() else {
            return false;
        };
        if kind.is_dir() {
            if !view_path.is_dir() || !upper_visible(&upper_path, &view_path) {
                return false;
            }
        } else if kind.is_file() {
            if !files_match(&upper_path, &view_path).unwrap_or(false) {
                return false;
            }
        } else if kind.is_symlink() {
            let matches = fs::read_link(&upper_path)
                .and_then(|expected| fs::read_link(&view_path).map(|actual| actual == expected))
                .unwrap_or(false);
            if !matches {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::worktree::add::WorktreeKind;
    use crate::commands::worktree::registry::worktree_admin_dir;
    use crate::commands::worktree::repo::{discover_repo, resolve_commit};
    use crate::commands::worktree::test_support::{add_git_worktree, Fixture};
    use anyhow::Result;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn overlay_marker_round_trips_through_common_admin_dir() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let worktree = fixture.root.join("wt");
        add_git_worktree(&repo, "wt", &worktree, &base, WorktreeKind::NewBranch, &[])?;
        assert!(state(&repo, &worktree).is_none());

        let state = State {
            overlay_dir: fixture.root.join("overlays/abc"),
            lower: Some(fixture.root.join("baseline")),
            dependencies: None,
        };
        write_marker(&worktree_admin_dir(&worktree)?, &state)?;
        assert_eq!(super::state(&repo, &worktree), Some(state));

        let saved_gitlink = fixture.root.join("saved-gitlink");
        fs::rename(worktree.join(".git"), &saved_gitlink)?;
        let registrations = registrations(&repo);
        assert!(registrations.iter().any(|(path, _)| path == &worktree));
        assert_eq!(branch(&repo, &worktree).as_deref(), Some("refs/heads/wt"));
        assert_eq!(worktree_for_branch(&repo, "wt"), Some(worktree.clone()));
        fs::rename(saved_gitlink, worktree.join(".git"))?;
        Ok(())
    }

    #[test]
    fn admin_dir_does_not_escape_to_the_common_git_dir_when_unmounted() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        // Mirrors production overlay worktrees, whose mountpoint lives inside the
        // common git dir itself (e.g. `.git/simgit/worktrees/<name>`).
        let worktree = repo.common_git_dir.join("simgit/worktrees/nested");
        add_git_worktree(
            &repo,
            "nested",
            &worktree,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let admin = admin_dir(&repo, &worktree).expect("admin dir while mounted");
        assert_ne!(admin, repo.common_git_dir);

        // An unmounted overlay exposes an empty mountpoint. Git's directory
        // discovery would otherwise climb past it and find the outer repo.
        fs::remove_file(worktree.join(".git"))?;
        assert_eq!(admin_dir(&repo, &worktree), Some(admin));
        Ok(())
    }

    #[test]
    fn overlay_health_requires_the_view_to_reflect_upperdir_data() -> Result<()> {
        let root = std::env::temp_dir().join(format!("simgit-overlay-health-{}", Uuid::new_v4()));
        let upper = root.join("upper");
        let view = root.join("view");
        fs::create_dir_all(upper.join("nested"))?;
        fs::create_dir_all(view.join("nested"))?;
        fs::write(upper.join("nested/result.txt"), "agent result")?;
        fs::write(view.join("nested/result.txt"), "agent result")?;
        assert!(upper_visible(&upper, &view));
        fs::write(view.join("nested/result.txt"), "stale result")?;
        assert!(!upper_visible(&upper, &view));
        let original = vec![b'x'; 32 * 1024 + 1];
        fs::write(upper.join("nested/result.txt"), &original)?;
        fs::write(view.join("nested/result.txt"), &original)?;
        assert!(upper_visible(&upper, &view));

        let mut changed = original.clone();
        changed[16 * 1024 + 1] = b'y';
        fs::write(view.join("nested/result.txt"), &changed)?;
        assert!(!upper_visible(&upper, &view));
        fs::write(
            view.join("nested/result.txt"),
            &original[..original.len() - 1],
        )?;
        assert!(!upper_visible(&upper, &view));
        changed = original;
        changed.push(b'y');
        fs::write(view.join("nested/result.txt"), &changed)?;
        assert!(!upper_visible(&upper, &view));
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
