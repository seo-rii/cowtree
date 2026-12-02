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
    verify_registration(c, w)?;
    restore_manager_lock(c, w)?;
    environment::ensure_idle(&c.common_dir, &w.path)
}

fn restore_manager_lock(c: &GitContext, w: &WorkspaceHandle) -> Result<()> {
    let lock = w.git_admin_dir.join("locked");
    let expected = reason(w);
    if fs::read_to_string(&lock).is_ok_and(|value| value.trim_end() == expected) {
        return Ok(());
    }
    // Ready launchers hold shared path leases. Serialize repairs, then
    // recheck both the native owner and the registration before changing it.
    let _allocation = repo_lock(c)?;
    verify_registration(c, w)?;
    match fs::read_to_string(&lock) {
        Ok(value) => ensure!(
            value.trim_end() == expected,
            "workspace lock has changed at {:?}",
            w.path
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            success(
                c.command()
                    .args(["worktree", "lock", "--reason"])
                    .arg(&expected)
                    .arg("--")
                    .arg(&w.path)
                    .status()?,
            )?;
            File::open(lock)?.sync_all()?;
            File::open(&w.git_admin_dir)?.sync_all()?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub fn recover_entry(c: &GitContext) -> Result<()> {
    let admin = git_path(c.command().args(["rev-parse", "--absolute-git-dir"]))?;
    recover_entry_at(c, &admin)
}

pub(crate) fn recover_entry_at(c: &GitContext, admin: &Path) -> Result<()> {
    // Entering an active user's hook is legal while holding its mutation lock.
    if admin.parent() != Some(c.common_dir.join("worktrees").as_path()) {
        return Ok(());
    }
    let id = match fs::read_to_string(admin.join("cowtree-id")) {
        Ok(id) => id,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure!(
                !fs::read(admin.join("locked")).is_ok_and(|b| b.starts_with(b"cowtree:")),
                "CWT_RECOVERY_REQUIRED missing workspace identity at {}",
                admin.display()
            );
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    let w = allocation_by_id(c, &id)?;
    if retired(&w.lifecycle) || (w.git_admin_dir == admin && c.cwd.starts_with(admin)) {
        return Ok(());
    }
    ensure!(
        w.git_admin_dir == admin && c.cwd.starts_with(&w.path),
        "CWT_RECOVERY_REQUIRED changed workspace registration"
    );
    if w.backend == "overlay" {
        let file = path_lock(c, &w.path)?;
        if file.try_lock().is_ok() {
            health(c, &w)?;
        }
    }
    Ok(())
}

pub fn reconcile(c: &GitContext) -> Result<Vec<serde_json::Value>> {
    let retained = store(c).join("retained");
    if retained.is_dir() && !retained.join("gitfiles-v1").is_file() {
        let _lock = repo_lock(c)?;
        migrate_retained(c)?;
    }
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
                "ready" | "environment_failed" | "hook_failed" => {
                    if !record_external_removal(c, &mut w)? {
                        health(c, &w)?;
                    }
                }
                "prepared"
                | "registration_uncertain"
                | "git_registered"
                | "git_ready"
                | "mount_requested"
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
                "backend_unavailable" => {
                    verify_unmaterialized(c, &w)?;
                    ensure!(w.replayable, "CWT_RECOVERY_REQUIRED use cowtree eject to retain the unpopulated checkout with its original Git configuration");
                    let origin =
                        GitContext::from_runner(c.git.clone(), &w.hook_invocation_cwd, &[])?;
                    ensure!(
                        origin.common_dir == c.common_dir,
                        "original checkout context changed"
                    );
                    let level = if w.environment_requested {
                        ReadyLevel::Environment
                    } else {
                        ReadyLevel::Git
                    };
                    if crate::project::backend_for_request(&origin, level)?.as_deref()
                        == Some("git-checkout")
                    {
                        w.backend = "git-checkout".into();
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
    health(c, &w)?;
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
    let live = if w.backend == "overlay" {
        worktree::healthy_registered(&c.common_dir, &w.path)?
    } else {
        true
    };
    // Read settings from the actual branch after a switch. An offline guard
    // cannot identify that branch until the exclusive repair remounts it.
    let mut level = if live {
        verify_registration(c, &w)?;
        crate::project::level_for_run(&GitContext::discover(&w.path)?, w.environment_requested)?
    } else {
        ReadyLevel::Git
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
        let original_id = w.workspace_id;
        let generation = w.generation;
        w = require(c, p)?;
        ensure!(
            w.workspace_id == original_id && w.generation == generation,
            "workspace was replaced before preparation"
        );
        health(c, &w)?;
        level = crate::project::level_for_run(
            &GitContext::discover(&w.path)?,
            w.environment_requested,
        )?;
        finish(c, &mut w, level, &())?;
        lease
            .try_lock_shared()
            .context("CWT_WORKSPACE_BUSY acquiring session lease")?;
    }
    let current = require(c, p)?;
    ensure!(
        current.workspace_id == w.workspace_id && current.generation == w.generation,
        "workspace changed while acquiring lease"
    );
    verify_registration(c, &w)?;
    restore_manager_lock(c, &w)?;
    environment::ensure_idle(&c.common_dir, &w.path)?;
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

fn check_git_operation(w: &WorkspaceHandle) -> Result<()> {
    for entry in fs::read_dir(&w.git_admin_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let bytes = name.as_bytes();
        let operation = matches!(
            bytes,
            b"index.lock"
                | b"HEAD.lock"
                | b"MERGE_HEAD"
                | b"CHERRY_PICK_HEAD"
                | b"REVERT_HEAD"
                | b"rebase-apply"
                | b"rebase-merge"
                | b"BISECT_START"
                | b"sequencer"
                | b"modules"
        ) || (bytes.starts_with(b"next-index-") && bytes.ends_with(b".lock"));
        ensure!(
            !operation,
            "CWT_WORKSPACE_BUSY Git operation or submodule data retained at {:?}",
            entry.path()
        );
    }
    Ok(())
}

fn check_tracked(c: &GitContext, w: &WorkspaceHandle) -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;
    let files = output(c.at(&w.path).args(["ls-files", "--stage", "-v", "-z"]))?;
    let mut flagged = Vec::new();
    for entry in files.split(|&b| b == 0).filter(|row| !row.is_empty()) {
        ensure!(
            entry.len() >= 3 && entry[1] == b' ',
            "invalid ls-files record"
        );
        let flag = entry[0];
        if !(flag.is_ascii_lowercase() || flag == b'S') {
            continue;
        }
        let record = &entry[2..];
        let tab = record
            .iter()
            .position(|&b| b == b'\t')
            .context("missing index pathname")?;
        let path = w.path.join(OsStr::from_bytes(&record[tab + 1..]));
        if flag.eq_ignore_ascii_case(&b'S')
            && path
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            continue; // The usual out-of-cone entry in a clean sparse checkout.
        }
        // Reinsert the indexed mode, object ID and stage in a private index.
        // This clears the ignore flags AND cached stat information so Git
        // actually rereads the worktree using its filter and filemode rules.
        flagged.extend_from_slice(record);
        flagged.push(0);
    }
    let mut status = c.at(&w.path);
    status.args(crate::git_runner::PRIVATE_INDEX_CONFIG).args([
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=no",
        "--ignore-submodules=none",
    ]);
    if flagged.is_empty() {
        ensure!(
            output(&mut status)?.is_empty(),
            "tracked or staged changes at {}",
            w.path.display()
        );
        return Ok(());
    }
    // Keep a split index beside its shared base. The UUID name also keeps
    // any in-flight Git helper from a previous crash on its own index.
    let scratch = w
        .git_admin_dir
        .join(format!("cowtree-inspect-{}", Uuid::new_v4()));
    let result = (|| -> Result<()> {
        fs::copy(w.git_admin_dir.join("index"), &scratch)?;
        let mut update = c
            .at(&w.path)
            .args(crate::git_runner::PRIVATE_INDEX_CONFIG)
            .args([
                "-c",
                "core.ignoreStat=false",
                "-c",
                "core.splitIndex=false",
                "-c",
                "core.sparseCheckout=false",
                "update-index",
                "-z",
                "--index-info",
            ])
            .env("GIT_INDEX_FILE", &scratch)
            .stdin(Stdio::piped())
            .spawn()?;
        let written = update
            .stdin
            .take()
            .context("missing index pipe")?
            .write_all(&flagged);
        let exit = update.wait()?;
        written?;
        success(exit)?;
        status.env("GIT_INDEX_FILE", &scratch);
        ensure!(
            output(&mut status)?.is_empty(),
            "tracked or staged changes at {}",
            w.path.display()
        );
        Ok(())
    })();
    let cleaned = fs::remove_file(scratch);
    result?;
    cleaned?;
    Ok(())
}

fn check_removable(c: &GitContext, w: &WorkspaceHandle) -> Result<()> {
    ensure!(
        w.user_lock_reason.is_none(),
        "workspace is locked by user: {:?}",
        w.user_lock_reason
    );
    check_git_operation(w)?;
    check_tracked(c, w)?;
    let locked = fs::read_to_string(w.git_admin_dir.join("locked"))?;
    ensure!(
        locked.trim_end() == reason(w),
        "workspace lock has changed; preserved {}",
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
    check_protected_refs(c, w)
}

// The live admin dir remains usable after its working directory is archived.
// Check again immediately before taking the registration out of Git's ref store.
fn check_protected_refs(c: &GitContext, w: &WorkspaceHandle) -> Result<()> {
    const PRIVATE: [&str; 3] = ["refs/worktree/", "refs/bisect/", "refs/rewritten/"];
    let shared = |filter: &str| -> Result<bool> {
        let refs = output(c.at(&c.common_dir).args([
            "--no-replace-objects",
            "for-each-ref",
            filter,
            "--format=%(refname)",
        ]))?;
        Ok(refs.split(|&b| b == b'\n').any(|name| {
            !name.is_empty()
                && !PRIVATE
                    .iter()
                    .any(|prefix| name.starts_with(prefix.as_bytes()))
        }))
    };
    let branch = c
        .at(&w.git_admin_dir)
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .output()?;
    ensure!(
        branch.status.success() || branch.status.code() == Some(1),
        "cannot identify HEAD"
    );
    if !branch.stdout.starts_with(b"refs/heads/") {
        ensure!(
            shared(&format!("--contains={}", oid(c, &w.git_admin_dir)?))?,
            "detached HEAD has no containing shared ref; preserve it before removal"
        );
    }
    // Ask Git for this workspace's actual refs, including reftable. A
    // symbolic HEAD on a shared branch says nothing about these objects.
    let private = output(
        c.at(&w.git_admin_dir)
            .args([
                "--no-replace-objects",
                "for-each-ref",
                "--format=%(objecttype) %(objectname) %(refname)",
            ])
            .args(PRIVATE),
    )?;
    for row in private.split(|&b| b == b'\n').filter(|row| !row.is_empty()) {
        let mut fields = row.splitn(3, |&b| b == b' ');
        let kind = fields.next().unwrap();
        let oid = std::str::from_utf8(fields.next().context("missing private ref object")?)?;
        let name = fields.next().context("missing private ref name")?;
        // An annotated tag carries its own object; a branch reaching its
        // peeled commit alone would not preserve the annotation.
        let filter = if kind == b"commit" {
            "--contains"
        } else {
            "--points-at"
        };
        ensure!(
            shared(&format!("{filter}={oid}"))?,
            "worktree-private ref {} has no protecting shared ref; preserve {oid} before removal",
            String::from_utf8_lossy(name)
        );
    }
    check_reflog(c, w)
}

// Reflog entries protect both the old and new OID. Let Git enumerate the
// entries for this registration, including reftable, then subtract the refs
// and reflogs of the common repository. Its HEAD and private logs survive
// retirement. Other linked worktrees can be retired concurrently, so their
// private history cannot supply that protection.
fn check_reflog(c: &GitContext, w: &WorkspaceHandle) -> Result<()> {
    use std::process::Stdio;

    // Keep explicitly named blobs, trees and tag objects along with commits.
    // A depth-zero tree filter skips the ordinary file graph of every commit.
    const WALK: [&str; 6] = [
        "--no-replace-objects",
        "rev-list",
        "--single-worktree",
        "--objects",
        "--no-object-names",
        "--filter=tree:0",
    ];
    let mut roots = c
        .at(&w.git_admin_dir)
        .args(WALK)
        .args(["--reflog", "--no-walk=unsorted"])
        .stdout(Stdio::piped())
        .spawn()?;
    let lost = output(
        c.at(&c.common_dir)
            .args(WALK)
            .args(["--max-count=1", "--not", "--all", "--reflog", "--stdin"])
            .stdin(roots.stdout.take().context("missing reflog pipe")?),
    );
    let status = roots.wait()?;
    let lost = lost?;
    success(status).context("inspect worktree reflog")?;
    if let Some(oid) = lost.split(|&b| b == b'\n').find(|line| !line.is_empty()) {
        bail!(
            "worktree reflog protects object {}; preserve it on a shared branch or tag before removal",
            String::from_utf8_lossy(oid)
        );
    }
    Ok(())
}

fn archive_paths(c: &GitContext, w: &WorkspaceHandle) -> Result<(PathBuf, PathBuf)> {
    let parent = w.path.parent().context("workspace has no parent")?;
    let files = parent.join(format!(".cowtree-retained-{}", w.workspace_id));
    let admin = store(c)
        .join("retained")
        .join(&w.workspace_id)
        .join("registration");
    Ok((files, admin))
}

// Git rejects a malformed gitfile before considering enclosing repositories.
// Keep the original pointer bytes as evidence for manual recovery.
fn guard_gitfile(w: &WorkspaceHandle, directory: &Path, logical_root: &Path) -> Result<bool> {
    if !directory.try_exists()? || directory.canonicalize()? != directory {
        return Ok(false);
    }
    let file = directory.join(".git");
    match file.symlink_metadata() {
        Ok(m) if !m.is_file() => return Ok(false),
        Ok(_) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    }
    let bytes = fs::read(&file)?;
    let mut guard = format!("# Retired cowtree {}\n", w.workspace_id).into_bytes();
    if bytes.starts_with(&guard) {
        return Ok(true);
    }
    let Some(link) = bytes.strip_prefix(b"gitdir: ") else {
        return Ok(false);
    };
    let target = Path::new(OsStr::from_bytes(link.strip_suffix(b"\n").unwrap_or(link)));
    if target.as_os_str().is_empty()
        || worktree::resolved_target(&logical_root.join(target))? != w.git_admin_dir
    {
        return Ok(false);
    }
    guard.extend_from_slice(&bytes);
    journal::write(&file, &guard)?;
    Ok(true)
}

fn guard_archive(
    c: &GitContext,
    w: &WorkspaceHandle,
    files: &Path,
    admin: &Path,
    legacy: bool,
) -> Result<()> {
    ensure!(
        admin.canonicalize()? == admin
            && fs::read(admin.join("cowtree-id"))? == w.workspace_id.as_bytes()
            && fs::read_to_string(admin.join("locked"))?.trim_end() == reason(w),
        "retained registration owner changed"
    );
    // Older archives may have been replaced by a new, legitimately
    // registered worktree. Its live backlink takes precedence.
    let live_backlink = |directory: &Path| -> Result<bool> {
        if !legacy {
            return Ok(false);
        }
        let back = match fs::read(w.git_admin_dir.join("gitdir")) {
            Ok(back) => back,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let back = OsStr::from_bytes(back.strip_suffix(b"\n").unwrap_or(&back));
        Ok(worktree::resolved_target(&w.git_admin_dir.join(back))? == directory.join(".git"))
    };
    if !live_backlink(files)? {
        let guarded = guard_gitfile(w, files, files)?;
        ensure!(
            guarded || legacy,
            "CWT_RECOVERY_REQUIRED retained Git pointer changed at {:?}",
            files
        );
    }
    if w.backend == "overlay" {
        if let Some(upper) = worktree::retained_upper(&c.common_dir, admin)? {
            // The pointer in the upper was created for the merged view.
            if !live_backlink(&upper)? {
                let guarded = guard_gitfile(w, &upper, files)?;
                ensure!(
                    guarded || legacy,
                    "CWT_RECOVERY_REQUIRED retained upper Git pointer changed at {:?}",
                    upper
                );
            }
        } else {
            ensure!(legacy, "CWT_RECOVERY_REQUIRED retained upper missing");
        }
    }
    Ok(())
}

// Caller holds the repository lock. Scan the old format once before
// allocating another Git admin name, or when the operator requests repair.
pub(super) fn migrate_retained(c: &GitContext) -> Result<()> {
    let root = store(c).join("retained");
    let marker = root.join("gitfiles-v1");
    if !root.is_dir() || marker.is_file() {
        return Ok(());
    }
    ensure!(root.canonicalize()? == root, "retained archive store moved");
    // Only a recorded retirement owns an archive. A user may also keep
    // unrelated directories or copies of individual registrations here.
    for w in allocation_history(c)? {
        if w.lifecycle != "removed" {
            continue;
        }
        let (files, admin) = archive_paths(c, &w)?;
        if admin.try_exists()? {
            guard_archive(c, &w, &files, &admin, true)?;
        }
    }
    journal::write(&marker, b"1\n")
}

fn archive(c: &GitContext, w: &WorkspaceHandle) -> Result<(PathBuf, PathBuf)> {
    let (files, admin) = archive_paths(c, w)?;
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
        if let Err(e) = worktree::deactivate_registered(&c.common_dir, &w.path) {
            // A strict unmount can fail while the original workspace is still
            // fully live. Return it immediately to its recorded readiness.
            if worktree::healthy_registered(&c.common_dir, &w.path).unwrap_or(false) {
                cancel_removal(c, &mut w)?;
            }
            return Err(e);
        }
    }
    verify_registration(c, &w)?;
    check_git_operation(&w)?;
    ensure!(
        fs::read_to_string(w.git_admin_dir.join("locked"))?.trim_end() == reason(&w),
        "lock changed during removal"
    );
    // Rename on each object's own volume. A concurrent save or an open FD
    // continues to refer to retained data. Git stops listing a registration
    // as soon as its administrative directory leaves common/worktrees.
    fs::rename(&w.path, &files)?;
    File::open(files.parent().unwrap())?.sync_all()?;
    finish_removal(c, &mut w, &files, &admin)?;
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

fn cancel_removal(c: &GitContext, w: &mut WorkspaceHandle) -> Result<()> {
    verify_registration(c, w)?;
    restore_manager_lock(c, w)?;
    let phase = match (w.git_readiness.as_str(), w.environment_readiness.as_str()) {
        ("ready", "failed") => "environment_failed",
        ("ready", _) => "ready",
        ("hook_failed", _) => "hook_failed",
        ("hook_outcome_unknown", _) => "hook_outcome_unknown",
        _ => bail!(
            "CWT_RECOVERY_REQUIRED interrupted checkout retained at {:?}",
            w.path
        ),
    };
    stage(c, w, phase, &())
}

fn resume_removal(c: &GitContext, w: &mut WorkspaceHandle) -> Result<()> {
    let (files, admin) = archive_paths(c, w)?;
    if !files.try_exists()? && !admin.try_exists()? && w.path.is_dir() {
        if w.backend == "overlay" {
            worktree::restore_deactivated(&c.common_dir, &w.path)?;
        }
        return cancel_removal(c, w);
    }
    ensure!(
        files.is_dir() && !w.path.try_exists()?,
        "CWT_RECOVERY_REQUIRED inspect original and retained path {:?}",
        files
    );
    finish_removal(c, w, &files, &admin)
}

fn finish_removal(
    c: &GitContext,
    w: &mut WorkspaceHandle,
    files: &Path,
    admin: &Path,
) -> Result<()> {
    if !admin.try_exists()? {
        check_git_operation(w)?;
        check_protected_refs(c, w)?;
        guard_archive(c, w, files, &w.git_admin_dir, false)?;
        fs::rename(&w.git_admin_dir, admin)?;
        File::open(w.git_admin_dir.parent().unwrap())?.sync_all()?;
        File::open(admin.parent().unwrap())?.sync_all()?;
    } else {
        // An interrupted older binary could have moved the registration
        // before guarding the archived directory.
        guard_archive(c, w, files, admin, false)?;
    }
    stage(c, w, "removed", &())
}
