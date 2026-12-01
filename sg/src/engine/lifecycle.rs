use super::*;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;

/// Verify a managed association before using Git's directory discovery. The
/// latter alone would discover an enclosing checkout at a missing mount.
pub(super) fn health(c: &GitContext, w: &WorkspaceHandle) -> Result<()> {
    ensure!(
        !w.lifecycle.starts_with("eject_")
            && !matches!(
                w.lifecycle.as_str(),
                "removing" | "ejecting" | "quarantined"
            ),
        "CWT_RECOVERY_REQUIRED interrupted {} at {}",
        w.lifecycle,
        w.path.display()
    );
    if w.backend == "overlay" {
        worktree::repair_registered(&c.common_dir, &w.path)?;
    }
    verify_registration(c, w)
}

pub fn recover_entry(c: &GitContext) -> Result<()> {
    // Entering an active user's hook is legal; the hook's worktree is already
    // materialized. Destructive operations take the exclusive lock themselves.
    for w in workspaces(c)? {
        if c.cwd.starts_with(&w.path) {
            if w.backend == "overlay" {
                let file = path_lock(c, &w.path)?;
                if file.try_lock().is_ok() {
                    health(c, &w)?;
                }
            }
            break;
        }
    }
    Ok(())
}

pub fn reconcile(c: &GitContext) -> Result<Vec<serde_json::Value>> {
    let mut reports = vec![];
    let mut unresolved = vec![];
    for mut w in workspaces(c)? {
        let file = path_lock(c, &w.path)?;
        match file.try_lock() {
            Ok(()) => (),
            Err(fs::TryLockError::WouldBlock) => {
                reports.push(serde_json::json!({"workspace_id":w.workspace_id,"state":"busy"}));
                continue;
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        w = require(c, &w.path)?;
        let result = (|| -> Result<()> {
            match w.lifecycle.as_str() {
                "ready" | "environment_failed" | "hook_failed" => health(c, &w)?,
                "prepared"
                | "registration_uncertain"
                | "git_registered"
                | "git_ready"
                | "materializing" => {
                    ensure!(
                        w.replayable,
                        "CWT_RECOVERY_REQUIRED checkout had invocation-specific Git settings"
                    );
                    if matches!(w.lifecycle.as_str(), "prepared" | "registration_uncertain") {
                        if !w.path.try_exists()? {
                            stage(c, &mut w, "rejected", &())?;
                            return Ok(());
                        }
                        adopt_registration(c, &mut w, &())?;
                    }
                    complete_create(c, &mut w, &())?;
                }
                "removing" => resume_removal(c, &mut w)?,
                phase if phase.starts_with("eject_") => conversion::resume(c, &mut w)?,
                "hook_finished" | "environment_preparing" => {
                    health(c, &w)?;
                    let level = if w.environment_requested {
                        ReadyLevel::Environment
                    } else {
                        ReadyLevel::Git
                    };
                    finish(c, &mut w, level, &())?;
                }
                "hook_started" | "hook_outcome_unknown" => {
                    w.git_readiness = "hook_outcome_unknown".into();
                    stage(c, &mut w, "hook_outcome_unknown", &())?;
                    bail!("CWT_HOOK_OUTCOME_UNKNOWN inspect hook effects and use cowtree eject to retain the checkout");
                }
                _ => bail!(
                    "CWT_RECOVERY_REQUIRED {} interrupted; preserved operation {}",
                    w.lifecycle,
                    w.operation_id
                ),
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                reports.push(serde_json::json!({"workspace_id":w.workspace_id,"state":w.lifecycle}))
            }
            Err(e) => unresolved.push(format!("{}: {e:#}", w.path.display())),
        }
    }
    ensure!(unresolved.is_empty(), "{}", unresolved.join("\n"));
    Ok(reports)
}

pub fn set_user_lock(c: &GitContext, p: &Path, reason: Option<&str>) -> Result<()> {
    let _guard = exclusive(c, &normalized(c, p)?)?;
    let mut w = require(c, p)?;
    verify_registration(c, &w)?;
    ensure!(
        reason.is_some() != w.user_lock_reason.is_some(),
        "user lock already in requested state"
    );
    w.user_lock_reason = reason.map(str::to_owned);
    let phase = w.lifecycle.clone();
    stage(c, &mut w, &phase, &())
}

pub fn run(c: &GitContext, p: &Path, args: &[OsString]) -> Result<i32> {
    let (program, argv) = args
        .split_first()
        .context("cowtree run requires a command")?;
    // The child and any cooperating descendants inherit the same kernel file
    // description. SIGKILL and PID reuse do not release another process's lease.
    let path = normalized(c, p)?;
    let mut lease = path_lock(c, &path)?;
    lease
        .try_lock_shared()
        .with_context(|| format!("CWT_WORKSPACE_BUSY {}", path.display()))?;
    let mut w = require(c, p)?;
    let level = if w.environment_requested {
        ReadyLevel::Environment
    } else {
        default_level(&GitContext::discover(&w.path).unwrap_or_else(|_| c.clone()))?
    };
    let live = if w.backend == "overlay" {
        worktree::healthy_registered(&c.common_dir, &w.path)?
    } else {
        true
    };
    let ready = live
        && w.lifecycle == "ready"
        && (level == ReadyLevel::Git
            || (w.environment_readiness == "ready"
                && environment::outputs_present(&c.common_dir, &path).unwrap_or(false)
                && environment::current_key(&c.common_dir, &path)
                    .is_ok_and(|key| Some(&key) == w.input_key.as_ref())));
    if !ready {
        drop(lease);
        lease = exclusive(c, &path)?;
        let original = w.workspace_id;
        w = require(c, p)?;
        ensure!(
            w.workspace_id == original,
            "workspace was replaced before preparation"
        );
        health(c, &w)?;
        finish(c, &mut w, level, &())?;
        lease
            .try_lock_shared()
            .context("CWT_WORKSPACE_BUSY acquiring session lease")?;
    }
    ensure!(
        require(c, p)?.workspace_id == w.workspace_id,
        "workspace changed while acquiring lease"
    );
    verify_registration(c, &w)?;
    let mut cmd = Command::new(program);
    cmd.current_dir(&path)
        .args(argv)
        .env("PWD", &path)
        .env("COWTREE_WORKSPACE_ID", &w.workspace_id);
    if level == ReadyLevel::Environment {
        environment::scope_command(&c.common_dir, &path, &mut cmd)?;
    }
    let fd = lease.as_raw_fd();
    // SAFETY: fcntl is async-signal-safe. lease keeps fd open until exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    match worktree::run_to_completion(&mut cmd) {
        Ok(s) => Ok(code(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("command not found: {:?}", program);
            Ok(127)
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("cannot execute {:?}", program);
            Ok(126)
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Default)]
pub struct RemovePolicy {
    pub expected_generation: Option<(String, u64)>,
}
#[derive(Serialize)]
pub struct RemoveReport {
    pub workspace_id: String,
    #[serde(with = "journal::path")]
    pub retained_files: PathBuf,
    #[serde(with = "journal::path")]
    pub retained_registration: PathBuf,
}

fn check_removable(c: &GitContext, w: &WorkspaceHandle) -> Result<()> {
    ensure!(
        w.user_lock_reason.is_none(),
        "workspace is locked by user: {:?}",
        w.user_lock_reason
    );
    let locked = fs::read_to_string(w.git_admin_dir.join("locked"))?;
    ensure!(
        locked.trim_end() == reason(w),
        "workspace lock has changed; preserved {}",
        w.path.display()
    );
    ensure!(
        output(c.at(&w.path).args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=no",
            "--ignore-submodules=none"
        ]))?
        .is_empty(),
        "tracked or staged changes at {}",
        w.path.display()
    );
    let others = output(c.at(&w.path).args(["ls-files", "--others", "-z"]))?;
    if !others.is_empty() {
        let roots = environment::disposable_roots(&c.common_dir, &w.path)?;
        for raw in others.split(|&v| v == 0).filter(|v| !v.is_empty()) {
            let path = Path::new(OsStr::from_bytes(raw));
            ensure!(
                roots.iter().any(|r| path.starts_with(r)),
                "CWT_UNKNOWN_IGNORED_DATA untracked or ignored data retained at {:?}",
                w.path.join(path)
            );
        }
    }
    let detached = c
        .at(&w.path)
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .output()?;
    if !detached.status.success() {
        ensure!(detached.status.code() == Some(1), "cannot identify HEAD");
        ensure!(
            !output(c.at(&w.path).args([
                "for-each-ref",
                "--contains=HEAD",
                "--format=%(refname)"
            ]))?
            .is_empty(),
            "detached HEAD has no containing ref; preserve it before removal"
        );
    }
    for name in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "BISECT_START",
        "sequencer",
        "modules",
    ] {
        ensure!(
            !w.git_admin_dir.join(name).try_exists()?,
            "Git operation or submodule data retained at {}",
            w.git_admin_dir.join(name).display()
        );
    }
    Ok(())
}

fn archive(c: &GitContext, w: &WorkspaceHandle) -> Result<(PathBuf, PathBuf)> {
    let parent = w.path.parent().context("workspace has no parent")?;
    let files = parent.join(format!(".cowtree-retained-{}", w.workspace_id));
    let admin = store(c)
        .join("retained")
        .join(&w.workspace_id)
        .join("registration");
    ensure!(
        !files.try_exists()? && !admin.try_exists()?,
        "archive path already occupied"
    );
    journal::directory(admin.parent().unwrap())?;
    Ok((files, admin))
}

pub fn remove_path(c: &GitContext, p: &Path) -> Result<RemoveReport> {
    remove(c, p, RemovePolicy::default())
}
pub fn remove(c: &GitContext, p: &Path, policy: RemovePolicy) -> Result<RemoveReport> {
    let _guard = exclusive(c, &normalized(c, p)?)?;
    let mut w = require(c, p)?;
    if let Some((id, gen)) = policy.expected_generation {
        ensure!(
            id == w.workspace_id && gen == w.generation,
            "cleanup token belongs to another workspace generation"
        );
    }
    health(c, &w)?;
    check_removable(c, &w)?;
    let (files, admin) = archive(c, &w)?;
    w.operation_id = Uuid::new_v4().to_string();
    stage(c, &mut w, "removing", &())?;
    if w.backend == "overlay" {
        worktree::deactivate_registered(&c.common_dir, &w.path)?;
    }
    verify_registration(c, &w)?;
    ensure!(
        fs::read_to_string(w.git_admin_dir.join("locked"))?.trim_end() == reason(&w),
        "lock changed during removal"
    );
    // Rename on each object's own volume. A concurrent save or an open FD
    // continues to refer to retained data. Git stops listing a registration
    // as soon as its administrative directory leaves common/worktrees.
    fs::rename(&w.path, &files)?;
    File::open(files.parent().unwrap())?.sync_all()?;
    fs::rename(&w.git_admin_dir, &admin)?;
    File::open(w.git_admin_dir.parent().unwrap())?.sync_all()?;
    File::open(admin.parent().unwrap())?.sync_all()?;
    stage(c, &mut w, "removed", &())?;
    Ok(RemoveReport {
        workspace_id: w.workspace_id,
        retained_files: files,
        retained_registration: admin,
    })
}

#[path = "eject.rs"]
mod conversion;
pub use conversion::eject;

pub fn gc(c: &GitContext) -> Result<serde_json::Value> {
    // Published dependency trees used by these manifests were copied into the
    // destination. An interrupted builder holds the same per-key lock. Keep
    // any reference (including failed creates) and every unrecognized entry.
    let mut retired = vec![];
    let mut kept = vec![];
    for w in workspaces(c)? {
        if !w.ephemeral || w.lifecycle != "ready" {
            continue;
        }
        match remove(
            c,
            &w.path,
            RemovePolicy {
                expected_generation: Some((w.workspace_id.clone(), w.generation)),
            },
        ) {
            Ok(report) => retired.push(report),
            Err(e) => {
                kept.push(serde_json::json!({"workspace_id":w.workspace_id,"reason":e.to_string()}))
            }
        }
    }
    let dir = store(c).join("snapshots/deps");
    environment::gc_staging(&c.common_dir)?;
    let mut removed = Vec::new();
    if !dir.try_exists()? {
        return Ok(serde_json::json!({"removed_snapshots":removed,"retired":retired,"kept":kept}));
    }
    ensure!(
        dir.canonicalize()? == dir,
        "CWT_RECOVERY_REQUIRED snapshot store moved or symlinked"
    );
    for item in fs::read_dir(&dir)? {
        let item = item?;
        let Some(key) = item.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if key.len() != 64
            || !key.bytes().all(|b| b.is_ascii_hexdigit())
            || !item.file_type()?.is_dir()
        {
            continue;
        }
        let file = journal::lock(&dir.join(format!("{key}.lock")))?;
        if file.try_lock().is_err() {
            continue;
        }
        let list = workspaces(c)?;
        if list.iter().any(|w| {
            w.dependency_snapshot.as_ref() == Some(&key)
                || w.dependency_lower.as_ref() == Some(&key)
                || matches!(
                    w.lifecycle.as_str(),
                    "prepared"
                        | "git_registered"
                        | "materializing"
                        | "mount_requested"
                        | "environment_preparing"
                )
        }) {
            continue;
        }
        // Only this publication format carries durable pins established under the same lock.
        if !item.path().join("cowtree-copy-only-v1").is_file()
            || (item.path().join("pins").try_exists()?
                && fs::read_dir(item.path().join("pins"))?.next().is_some())
        {
            continue;
        }
        fs::remove_dir_all(item.path())?;
        removed.push(key);
    }
    Ok(serde_json::json!({"removed_snapshots":removed,"retired":retired,"kept":kept}))
}

fn resume_removal(c: &GitContext, w: &mut WorkspaceHandle) -> Result<()> {
    let files = w
        .path
        .parent()
        .context("missing archive parent")?
        .join(format!(".cowtree-retained-{}", w.workspace_id));
    let admin = store(c)
        .join("retained")
        .join(&w.workspace_id)
        .join("registration");
    ensure!(
        files.is_dir() && !w.path.try_exists()?,
        "CWT_RECOVERY_REQUIRED inspect original and retained path {:?}",
        files
    );
    if !admin.try_exists()? {
        ensure!(
            fs::read(w.git_admin_dir.join("cowtree-id"))? == w.workspace_id.as_bytes()
                && fs::read_to_string(w.git_admin_dir.join("locked"))?.trim_end() == reason(w),
            "registration owner changed"
        );
        fs::rename(&w.git_admin_dir, &admin)?;
        File::open(w.git_admin_dir.parent().unwrap())?.sync_all()?;
        File::open(admin.parent().unwrap())?.sync_all()?;
    }
    ensure!(
        fs::read(admin.join("cowtree-id"))? == w.workspace_id.as_bytes(),
        "retained registration owner changed"
    );
    stage(c, w, "removed", &())
}
