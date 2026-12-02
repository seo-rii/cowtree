//! Managed linked worktrees. Git assigns refs and administration directories.
//! Allocation locks are short except for the destination being populated.
//! User hooks and package installs never run while holding a repository lock.
pub use crate::git_runner::GitContext;
use crate::git_runner::GitExit;
use crate::{commands::worktree, environment, git_compat, journal};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use uuid::Uuid;

mod lifecycle;
pub(crate) use lifecycle::recover_entry_at;
pub use lifecycle::{
    eject, gc, reconcile, recover_entry, remove, remove_path, run, set_user_lock, RemovePolicy,
    RemoveReport,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadyLevel {
    Git,
    Environment,
}

pub struct CreateRequest {
    pub args: Vec<OsString>,
    pub path: PathBuf,
    pub level: ReadyLevel,
}

pub struct CreatePlan {
    context: GitContext,
    request: CreateRequest,
    pub destination: PathBuf,
    pub backend: String,
    backend_request: Option<String>,
    ephemeral: bool,
}

impl CreatePlan {
    /// Record eligibility for automatic retirement in the initial intent.
    pub fn with_ephemeral(mut self, ephemeral: bool) -> Self {
        self.ephemeral = ephemeral;
        self
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct WorkspaceHandle {
    pub schema: u32,
    pub workspace_id: String,
    pub repo_id: String,
    pub generation: u64,
    #[serde(default)]
    pub ephemeral: bool,
    #[serde(with = "journal::path")]
    pub path: PathBuf,
    #[serde(with = "journal::path")]
    pub git_admin_dir: PathBuf,
    #[serde(default, with = "journal::path", skip_serializing_if = "empty_path")]
    pub hook_invocation_cwd: PathBuf,
    pub backend: String,
    #[serde(default)]
    pub backend_required: bool,
    pub lifecycle: String,
    pub git_readiness: String,
    pub environment_readiness: String,
    pub dependency_snapshot: Option<String>,
    pub dependency_lower: Option<String>,
    #[serde(default)]
    pub replayable: bool,
    pub input_key: Option<String>,
    pub source_snapshot: Option<String>,
    pub manager_lock: bool,
    pub user_lock_reason: Option<String>,
    pub creation_operation: String,
    pub operation_id: String,
    pub degraded_reason: Option<String>,
    pub environment_requested: bool,
    pub head_at_creation: Option<String>,
}

fn empty_path(path: &Path) -> bool {
    path.as_os_str().is_empty()
}

pub trait EventSink {
    fn transition(&self, workspace: &WorkspaceHandle);
}
impl EventSink for () {
    fn transition(&self, _: &WorkspaceHandle) {}
}

pub(crate) fn store(c: &GitContext) -> PathBuf {
    c.common_dir.join("cowtree")
}
pub fn enabled(c: &GitContext) -> bool {
    store(c).join("enabled").is_file()
}
pub fn default_level(c: &GitContext) -> Result<ReadyLevel> {
    Ok(crate::project::load_project(c)?.level)
}

fn repository_index() -> Result<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .map(|p| p.join("cowtree/repositories"))
        .context("cannot locate user state directory")
}

fn repo_lock(c: &GitContext) -> Result<File> {
    let lock = journal::lock(&store(c).join("locks/repo"))?;
    lock.lock()?;
    Ok(lock)
}

// Caller holds the repository lock while publishing the first workspace intent
// or enabling creation. Disable can then safely retire the last index entry.
fn repo_identity(c: &GitContext) -> Result<String> {
    let file = store(c).join("repo.json");
    let state = repository_index()?;
    let id = if file.try_exists()? {
        let v: serde_json::Value = journal::read(&file)?;
        ensure!(v["schema"] == 1, "unsupported cowtree repository schema");
        v["repo_id"]
            .as_str()
            .context("missing repository UUID")?
            .to_owned()
    } else {
        let id = Uuid::new_v4().to_string();
        journal::save(&file, &serde_json::json!({"schema":1,"repo_id":id}))?;
        id
    };
    journal::checked_uuid(&id)?;
    let index = state.join(&id);
    let identity_lock = journal::lock(&state.join(format!(".{id}.lock")))?;
    identity_lock.lock()?;
    if index.try_exists()? {
        let old = fs::read(&index)?;
        let old = Path::new(OsStr::from_bytes(&old));
        if old != c.common_dir && old.try_exists()? {
            let identity = old.join("cowtree/repo.json");
            if identity.try_exists()? {
                let occupant: serde_json::Value = journal::read(&identity)?;
                let other = occupant["repo_id"]
                    .as_str()
                    .context("missing repository UUID")?;
                journal::checked_uuid(other)?;
                ensure!(
                    occupant["schema"] == 1 && other != id,
                    "repository UUID collision with {}",
                    old.display()
                );
            } else {
                let occupant = GitContext::from_runner(c.git.clone(), old, &[])?;
                ensure!(
                    occupant.common_dir == old,
                    "cannot identify the repository at the former location {}",
                    old.display()
                );
            }
        }
    }
    if fs::read(&index).ok().as_deref() != Some(c.common_dir.as_os_str().as_bytes()) {
        journal::write(&index, c.common_dir.as_os_str().as_bytes())?;
    }
    Ok(id)
}

pub fn enable(c: &GitContext, preset: Option<&str>) -> Result<()> {
    enable_with_paths(c, preset, &[])
}

pub(crate) fn enable_with_paths(
    c: &GitContext,
    preset: Option<&str>,
    paths: &[PathBuf],
) -> Result<()> {
    ensure!(
        preset.is_none() || preset == Some("bun-sveltekit"),
        "unsupported preset"
    );
    ensure!(
        paths.is_empty() || preset.is_some(),
        "--copy-local requires the bun-sveltekit preset"
    );
    let _lock = repo_lock(c)?;
    repo_identity(c)?;
    let publish = || -> Result<()> {
        let marker = if preset.is_some() {
            let top = git_path(c.command().args(["rev-parse", "--show-toplevel"]))?;
            environment::enable_with_paths(&c.common_dir, &top, paths)?;
            b"bun-sveltekit\n".as_slice()
        } else {
            b"git\n"
        };
        journal::write(&store(c).join("enabled"), marker)
    };
    if let Err(error) = publish() {
        forget_if_unused(c)?;
        return Err(error);
    }
    Ok(())
}

pub(crate) fn default_environment(c: &GitContext, grant: bool) -> Result<bool> {
    match fs::read(store(c).join("enabled")) {
        Ok(bytes) => match bytes.as_slice() {
            b"git\n" => Ok(false),
            b"1\n" | b"bun-sveltekit\n" => Ok(grant),
            _ => bail!("unknown cowtree enable marker"),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn forget_if_unused(c: &GitContext) -> Result<()> {
    if enabled(c) || !workspaces(c)?.is_empty() || !store(c).join("repo.json").try_exists()? {
        return Ok(());
    }
    let identity: serde_json::Value = journal::read(&store(c).join("repo.json"))?;
    let id = identity["repo_id"]
        .as_str()
        .context("missing repository UUID")?;
    journal::checked_uuid(id)?;
    let state = repository_index()?;
    let lock = journal::lock(&state.join(format!(".{id}.lock")))?;
    lock.lock()?;
    let entry = state.join(id);
    if entry.try_exists()? && fs::read(&entry)? == c.common_dir.as_os_str().as_bytes() {
        fs::remove_file(entry)?;
        File::open(state)?.sync_all()?;
    }
    Ok(())
}

pub fn disable(c: &GitContext) -> Result<()> {
    let _lock = repo_lock(c)?;
    match fs::remove_file(store(c).join("enabled")) {
        Ok(()) => File::open(store(c))?.sync_all()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    forget_if_unused(c)
}

fn code(s: ExitStatus) -> i32 {
    s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(1))
}
fn success(s: ExitStatus) -> Result<()> {
    if s.success() {
        Ok(())
    } else {
        Err(GitExit(code(s)).into())
    }
}
fn output(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.output()?;
    if !out.status.success() {
        bail!(
            "Git failed ({}): {}",
            code(out.status),
            String::from_utf8_lossy(&out.stderr).trim_end()
        );
    }
    Ok(out.stdout)
}
pub(crate) fn git_path(cmd: &mut Command) -> Result<PathBuf> {
    let b = output(cmd)?;
    Ok(Path::new(OsStr::from_bytes(b.strip_suffix(b"\n").unwrap_or(&b))).to_owned())
}
fn oid(c: &GitContext, p: &Path) -> Result<String> {
    let bytes = output(c.at(p).args(["rev-parse", "--verify", "HEAD"]))?;
    let s = std::str::from_utf8(&bytes)?.trim();
    ensure!(
        matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid Git object id"
    );
    Ok(s.into())
}
fn normalized(c: &GitContext, p: &Path) -> Result<PathBuf> {
    worktree::resolved_target(&c.cwd.join(p))
}

fn path_lock(c: &GitContext, p: &Path) -> Result<File> {
    let key = journal::hex(&Sha256::digest(p.as_os_str().as_bytes()));
    journal::lock(&store(c).join("locks").join(key))
}
fn exclusive(c: &GitContext, p: &Path) -> Result<File> {
    let file = path_lock(c, p)?;
    file.try_lock()
        .with_context(|| format!("CWT_WORKSPACE_BUSY {}", p.display()))?;
    Ok(file)
}
fn manifest(c: &GitContext, w: &WorkspaceHandle) -> PathBuf {
    store(c)
        .join("workspaces")
        .join(format!("{}.json", w.workspace_id))
}
fn stage(
    c: &GitContext,
    w: &mut WorkspaceHandle,
    phase: &str,
    events: &dyn EventSink,
) -> Result<()> {
    w.lifecycle = phase.into();
    // Write intent first. The operation is authoritative across an interrupted pair.
    journal::save(
        &store(c)
            .join("operations")
            .join(format!("{}.json", w.operation_id)),
        w,
    )?;
    journal::save(&manifest(c, w), w)?;
    if retired(phase) && !enabled(c) {
        let _lock = repo_lock(c)?;
        forget_if_unused(c)?;
    }
    events.transition(w);
    Ok(())
}

pub(crate) fn retired(phase: &str) -> bool {
    matches!(
        phase,
        "rejected" | "removed" | "externally_removed" | "ejected"
    )
}

pub fn workspaces(c: &GitContext) -> Result<Vec<WorkspaceHandle>> {
    let mut found = allocation_history(c)?;
    found.retain(|w| !retired(&w.lifecycle));
    Ok(found)
}

pub(crate) fn allocation_history(c: &GitContext) -> Result<Vec<WorkspaceHandle>> {
    let dir = store(c).join("workspaces");
    if !dir.try_exists()? {
        return Ok(vec![]);
    }
    let mut found = vec![];
    for item in fs::read_dir(dir)? {
        let p = item?.path();
        if p.extension() != Some(OsStr::new("json")) {
            continue;
        }
        found.push(read_workspace(c, &p)?);
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}
pub(crate) fn allocation_by_id(c: &GitContext, id: &str) -> Result<WorkspaceHandle> {
    journal::checked_uuid(id)?;
    read_workspace(c, &store(c).join("workspaces").join(format!("{id}.json")))
}

fn read_workspace(c: &GitContext, p: &Path) -> Result<WorkspaceHandle> {
    let w: WorkspaceHandle = journal::read(p)?;
    ensure!(w.schema == 1, "unsupported workspace schema");
    journal::checked_uuid(&w.operation_id)?;
    journal::checked_uuid(&w.workspace_id)?;
    ensure!(p == manifest(c, &w), "invalid manifest identity");
    let op: WorkspaceHandle = journal::read(
        &store(c)
            .join("operations")
            .join(format!("{}.json", w.operation_id)),
    )?;
    ensure!(
        op.schema == 1
            && op.workspace_id == w.workspace_id
            && op.path == w.path
            && op.repo_id == w.repo_id
            && op.operation_id == w.operation_id,
        "invalid operation identity"
    );
    Ok(op)
}
fn lookup(c: &GitContext, p: &Path) -> Result<Option<WorkspaceHandle>> {
    let p = normalized(c, p)?;
    Ok(workspaces(c)?.into_iter().find(|w| w.path == p))
}
pub fn managed(c: &GitContext, p: &Path) -> Result<bool> {
    Ok(lookup(c, p)?.is_some())
}
fn require(c: &GitContext, p: &Path) -> Result<WorkspaceHandle> {
    lookup(c, p)?.with_context(|| format!("unmanaged workspace {}", p.display()))
}
fn verify_registration(c: &GitContext, w: &WorkspaceHandle) -> Result<()> {
    ensure!(
        w.path.join(".git").is_file()
            && w.git_admin_dir.parent() == Some(c.common_dir.join("worktrees").as_path()),
        "CWT_RECOVERY_REQUIRED invalid linked worktree at {}",
        w.path.display()
    );
    let admin =
        git_path(c.at(&w.path).args(["rev-parse", "--absolute-git-dir"]))?.canonicalize()?;
    let back = fs::read(admin.join("gitdir"))?;
    let back = Path::new(OsStr::from_bytes(back.strip_suffix(b"\n").unwrap_or(&back)));
    ensure!(
        admin == w.git_admin_dir
            && admin.join(back).canonicalize()? == w.path.join(".git")
            && fs::read(admin.join("cowtree-id"))? == w.workspace_id.as_bytes(),
        "CWT_RECOVERY_REQUIRED registration identity changed at {}",
        w.path.display()
    );
    Ok(())
}
fn reason(w: &WorkspaceHandle) -> String {
    format!("cowtree:{}", w.workspace_id)
}

pub fn plan_create(c: &GitContext, request: CreateRequest) -> Result<CreatePlan> {
    let path = git_compat::add_path(&request.args).context("unsupported cowtree add arguments")?;
    let destination = normalized(c, &path)?;
    ensure!(
        destination == normalized(c, &request.path)? && !destination.starts_with(&c.common_dir),
        "invalid allocation path"
    );
    let backend_request = crate::project::backend_for_request(c, request.level)?;
    let backend =
        if !c.has_overrides() && destination.to_str().is_some() && c.cwd.to_str().is_some() {
            worktree::registered_backend_for(
                &c.cwd,
                &destination,
                backend_request.as_deref().unwrap_or("auto"),
                git_compat::checkout_start(c, &request.args)?.as_deref(),
            )?
        } else {
            ensure!(
                backend_request
                    .as_deref()
                    .is_none_or(|b| b == "git-checkout"),
                "CWT_CAPABILITY_UNAVAILABLE checkout context requires native Git"
            );
            "git-checkout"
        };
    Ok(CreatePlan {
        context: c.clone(),
        request,
        destination,
        backend: backend.into(),
        backend_request,
        ephemeral: false,
    })
}

pub fn apply_create(plan: CreatePlan, events: &dyn EventSink) -> Result<WorkspaceHandle> {
    let c = &plan.context;
    let path = plan.destination;
    ensure!(
        path == normalized(c, &plan.request.path)?,
        "destination changed since planning"
    );
    ensure!(
        plan.backend_request == crate::project::backend_for_request(c, plan.request.level)?,
        "project backend changed since planning"
    );
    let _guard = exclusive(c, &path)?;
    let repo_guard = repo_lock(c)?;
    let repo_id = repo_identity(c)?;
    lifecycle::migrate_retained(c)?;
    ensure!(
        !managed(c, &path)?,
        "destination already belongs to a cowtree operation"
    );
    let id = Uuid::new_v4().to_string();
    let op = Uuid::new_v4().to_string();
    let mut w = WorkspaceHandle {
        schema: 1,
        workspace_id: id,
        generation: 1,
        ephemeral: plan.ephemeral,
        repo_id,
        path,
        git_admin_dir: PathBuf::new(),
        hook_invocation_cwd: c.cwd.clone(),
        backend: plan.backend,
        backend_required: plan.backend_request.is_some(),
        lifecycle: String::new(),
        git_readiness: "pending".into(),
        environment_readiness: "pending".into(),
        dependency_snapshot: None,
        dependency_lower: None,
        replayable: !c.has_overrides()
            && !std::env::vars_os().any(|(k, _)| k.as_bytes().starts_with(b"GIT_CONFIG")),
        input_key: None,
        source_snapshot: None,
        manager_lock: true,
        user_lock_reason: None,
        creation_operation: op.clone(),
        operation_id: op,
        degraded_reason: None,
        environment_requested: plan.request.level == ReadyLevel::Environment,
        head_at_creation: None,
    };
    if w.backend == "git-checkout" {
        w.degraded_reason =
            Some("native checkout selected for this destination and checkout recipe".into());
        eprintln!("cowtree: {}", w.degraded_reason.as_deref().unwrap());
    }
    stage(c, &mut w, "prepared", &())?;
    drop(repo_guard);
    events.transition(&w);
    let status = c
        .command()
        .args(["worktree", "add", "--no-checkout", "--lock", "--reason"])
        .arg(reason(&w))
        .args(plan.request.args)
        .status()?;
    if !status.success() {
        // A Git failure can still have allocated a registration. Never repeat add.
        let owned = w.path.join(".git").is_file()
            && git_path(c.at(&w.path).args(["rev-parse", "--absolute-git-dir"]))
                .ok()
                .and_then(|a| fs::read_to_string(a.join("locked")).ok())
                .is_some_and(|s| s.trim_end() == reason(&w));
        stage(
            c,
            &mut w,
            if owned {
                "registration_uncertain"
            } else {
                "rejected"
            },
            events,
        )?;
        success(status)?;
    }
    adopt_registration(c, &mut w, events)?;
    complete_create(c, &mut w, events)?;
    Ok(w)
}

fn adopt_registration(
    c: &GitContext,
    w: &mut WorkspaceHandle,
    events: &dyn EventSink,
) -> Result<()> {
    w.git_admin_dir =
        git_path(c.at(&w.path).args(["rev-parse", "--absolute-git-dir"]))?.canonicalize()?;
    ensure!(
        w.git_admin_dir.parent() == Some(c.common_dir.join("worktrees").as_path()),
        "invalid Git administration directory"
    );
    ensure!(
        fs::read_to_string(w.git_admin_dir.join("locked"))?.trim_end() == reason(w),
        "CWT_RECOVERY_REQUIRED registration belongs to a different owner"
    );
    let marker = w.git_admin_dir.join("cowtree-id");
    if marker.try_exists()? {
        ensure!(
            fs::read(&marker)? == w.workspace_id.as_bytes(),
            "registration owner changed"
        );
    } else {
        journal::write(&marker, w.workspace_id.as_bytes())?;
    }
    w.head_at_creation = Some(oid(c, &w.path)?);
    stage(c, w, "git_registered", events)
}

/// An unavailable checkout can be released without converting a mount only
/// while its Git registration is intact and no managed layer was acquired.
fn verify_unmaterialized(c: &GitContext, w: &WorkspaceHandle) -> Result<()> {
    verify_registration(c, w)?;
    ensure!(
        w.source_snapshot.is_none()
            && w.dependency_lower.is_none()
            && [
                "simgit-overlay",
                "cowtree-source",
                "cowtree-dependency-lower"
            ]
            .iter()
            .all(|name| missing_entry(&w.git_admin_dir.join(name)).unwrap_or(false)),
        "CWT_RECOVERY_REQUIRED registered checkout already owns materialization state"
    );
    Ok(())
}

fn complete_create(c: &GitContext, w: &mut WorkspaceHandle, events: &dyn EventSink) -> Result<()> {
    verify_registration(c, w)?;
    ensure!(
        w.head_at_creation.as_deref() == Some(oid(c, &w.path)?.as_str()),
        "CWT_RECOVERY_REQUIRED HEAD changed during creation"
    );
    if w.lifecycle != "git_ready" {
        ensure!(
            fs::read_dir(&w.path)?
                .collect::<std::io::Result<Vec<_>>>()?
                .iter()
                .all(|e| e.file_name() == ".git")
                && !w.git_admin_dir.join("index").try_exists()?,
            "CWT_RECOVERY_REQUIRED partial checkout retained at {}",
            w.path.display()
        );
        if w.backend != "git-checkout"
            && !worktree::registered_source_compatible(
                &w.path,
                &w.backend,
                w.head_at_creation
                    .as_deref()
                    .context("missing registered HEAD")?,
            )?
        {
            if w.backend_required {
                verify_unmaterialized(c, w)?;
                stage(c, w, "backend_unavailable", events)?;
                bail!("CWT_CAPABILITY_UNAVAILABLE: {} cannot materialize the registered HEAD at {:?}; set workspace.backend to git-checkout and run cowtree repair, or run cowtree eject to retain the unpopulated registration", w.backend, w.path);
            }
            let reason = format!(
                "registered checkout requires native Git instead of {}",
                w.backend
            );
            eprintln!("cowtree: {reason}");
            w.degraded_reason = Some(reason);
            w.backend = "git-checkout".into();
        }
        stage(c, w, "materializing", events)?;
        if w.backend == "git-checkout" {
            success(
                c.at(&w.path)
                    .args(["read-tree", "--reset", "-u", "HEAD"])
                    .status()?,
            )?;
        } else {
            let lower = if let Some(key) = &w.dependency_lower {
                let layer = environment::pinned_lower(&c.common_dir, key, &w.workspace_id)?;
                Some((key.clone(), layer))
            } else if w.backend == "overlay" && w.environment_requested {
                environment::pin_lower(
                    &c.common_dir,
                    &c.cwd,
                    w.head_at_creation.as_deref().context("missing HEAD")?,
                    &w.workspace_id,
                )?
            } else {
                None
            };
            if let Some((key, _)) = &lower {
                w.dependency_lower = Some(key.clone());
                journal::write(
                    &w.git_admin_dir.join("cowtree-dependency-lower"),
                    key.as_bytes(),
                )?;
                stage(c, w, "mount_requested", events)?;
            }
            let selected = worktree::materialize_registered(
                &w.path,
                &w.backend,
                w.head_at_creation
                    .as_deref()
                    .context("missing registered HEAD")?,
                lower.as_ref().map(|(_, path)| path.as_path()),
                w.backend_required,
            )?;
            if selected != w.backend {
                let reason = format!(
                    "{} unavailable for registered checkout; using {selected}",
                    w.backend
                );
                eprintln!("cowtree: {reason}");
                w.degraded_reason = Some(reason);
                w.backend = selected;
            }
        }
        if w.backend != "overlay" {
            if let Some(key) = w.dependency_lower.take() {
                ensure!(
                    !w.git_admin_dir.join("simgit-overlay").try_exists()?,
                    "CWT_RECOVERY_REQUIRED ambiguous mount fallback"
                );
                environment::release_lower(&c.common_dir, &key, &w.workspace_id)?;
                if w.git_admin_dir
                    .join("cowtree-dependency-lower")
                    .try_exists()?
                {
                    fs::remove_file(w.git_admin_dir.join("cowtree-dependency-lower"))?;
                }
            }
        }
        w.source_snapshot = fs::read_to_string(w.git_admin_dir.join("cowtree-source"))
            .ok()
            .map(|s| s.trim_end().to_owned());
        // Native worktree add completes checkout with reset, which records
        // the previous (already registered) HEAD before invoking user hooks.
        success(
            c.at(&w.path)
                .args([
                    "update-ref",
                    "ORIG_HEAD",
                    w.head_at_creation
                        .as_deref()
                        .context("missing checkout HEAD")?,
                ])
                .status()?,
        )?;
        w.git_readiness = "materialized".into();
        stage(c, w, "git_ready", events)?;
    }
    let head = w
        .head_at_creation
        .clone()
        .context("missing checkout HEAD")?;
    // Before this field was recorded, the hook looked up its settings from
    // the registered destination. Preserve that behavior for older intents.
    let invoking = if empty_path(&w.hook_invocation_cwd) {
        w.path.clone()
    } else {
        w.hook_invocation_cwd.clone()
    };
    if invoking != c.cwd {
        ensure!(
            invoking.is_absolute()
                && GitContext::from_runner(c.git.clone(), &invoking, &[])
                    .is_ok_and(|origin| origin.common_dir == c.common_dir),
            "CWT_RECOVERY_REQUIRED original checkout for the hook is unavailable at {}",
            invoking.display()
        );
    }
    stage(c, w, "hook_started", events)?;
    let status = worktree::checkout_hook::run(&c.git, &invoking, &w.path, Some(&head))?;
    if status != 0 {
        w.git_readiness = "hook_failed".into();
        stage(c, w, "hook_failed", events)?;
        return Err(GitExit(status)).with_context(|| {
            format!(
                "post-checkout failed; worktree retained at {}",
                w.path.display()
            )
        });
    }
    w.git_readiness = "ready".into();
    stage(c, w, "hook_finished", events)?;
    let level = if w.environment_requested {
        ReadyLevel::Environment
    } else {
        ReadyLevel::Git
    };
    finish(c, w, level, events)
}
fn finish(
    c: &GitContext,
    w: &mut WorkspaceHandle,
    level: ReadyLevel,
    events: &dyn EventSink,
) -> Result<()> {
    ensure!(
        w.git_readiness == "ready",
        "CWT_RECOVERY_REQUIRED checkout at {} is {}",
        w.path.display(),
        w.lifecycle
    );
    if level == ReadyLevel::Environment {
        ensure!(
            environment::enabled(&c.common_dir),
            "repository lacks an enabled environment preset"
        );
        if w.environment_readiness != "ready"
            || !environment::outputs_present(&c.common_dir, &w.path).unwrap_or(false)
            || environment::current_key(&c.common_dir, &w.path).ok() != w.input_key
        {
            w.environment_readiness = "preparing".into();
            stage(c, w, "environment_preparing", events)?;
            match environment::prepare(&c.common_dir, &w.path) {
                Ok(report) => {
                    w.input_key = Some(report.input_key);
                    w.dependency_snapshot = report.dependency_snapshot;
                    w.environment_readiness = "ready".into();
                }
                Err(err) => {
                    w.environment_readiness = "failed".into();
                    stage(c, w, "environment_failed", events)?;
                    return Err(err).with_context(|| {
                        format!(
                            "CWT_ENVIRONMENT_FAILED {} retained; retry cowtree prepare {:?}",
                            w.path.display(),
                            w.path
                        )
                    });
                }
            }
        }
    } else if w.environment_readiness == "pending" {
        w.environment_readiness = "unprepared".into();
    }
    stage(c, w, "ready", events)
}

pub fn ensure_ready(c: &GitContext, p: &Path, level: ReadyLevel) -> Result<WorkspaceHandle> {
    let path = normalized(c, p)?;
    let _guard = exclusive(c, &path)?;
    let w = require(c, &path)?;
    ready_locked(c, w, level)
}

/// Prepare this allocation only while it still owns its path. A delayed
/// agent replay must not initialize a subsequent workspace at the same path.
pub fn ensure_allocation_ready(
    c: &GitContext,
    expected: &WorkspaceHandle,
    level: ReadyLevel,
) -> Result<WorkspaceHandle> {
    let _guard = exclusive(c, &expected.path)?;
    let w = require(c, &expected.path)?;
    ensure!(
        w.workspace_id == expected.workspace_id && w.generation == expected.generation,
        "workspace changed since agent allocation"
    );
    ready_locked(c, w, level)
}

fn ready_locked(
    c: &GitContext,
    mut w: WorkspaceHandle,
    level: ReadyLevel,
) -> Result<WorkspaceHandle> {
    lifecycle::health(c, &w)?;
    finish(c, &mut w, level, &())?;
    Ok(w)
}

// A dangling symlink is still an occupied entry. Access and I/O errors
// must remain distinguishable from proven absence.
fn missing_entry(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error).with_context(|| format!("inspect {:?}", path)),
    }
}

fn record_external_removal(c: &GitContext, w: &mut WorkspaceHandle) -> Result<bool> {
    if !matches!(w.backend.as_str(), "git-checkout" | "cow-clone")
        || w.dependency_lower.is_some()
        || w.git_admin_dir.parent() != Some(c.common_dir.join("worktrees").as_path())
        || !missing_entry(&w.git_admin_dir)?
        || !missing_entry(&w.path)?
    {
        return Ok(false);
    }
    let registrations = output(c.command().args(["worktree", "list", "--porcelain", "-z"]))?;
    let still_registered = registrations
        .split(|b| *b == 0)
        .filter_map(|line| line.strip_prefix(b"worktree "))
        .any(|path| path == w.path.as_os_str().as_bytes());
    ensure!(
        !still_registered,
        "CWT_RECOVERY_REQUIRED Git still registers {:?}",
        w.path
    );
    w.operation_id = Uuid::new_v4().to_string();
    w.git_readiness = "unavailable".into();
    w.environment_readiness = "unavailable".into();
    w.manager_lock = false;
    w.degraded_reason = Some("Git registration and worktree disappeared outside cowtree".into());
    stage(c, w, "externally_removed", &())?;
    Ok(true)
}

pub fn status(c: &GitContext, p: Option<&Path>) -> Result<Vec<WorkspaceHandle>> {
    let mut list = match p {
        Some(p) => vec![require(c, p)?],
        None => workspaces(c)?,
    };
    for w in &mut list {
        if w.backend == "overlay"
            && w.lifecycle == "ready"
            && !worktree::healthy_registered(&c.common_dir, &w.path)?
        {
            w.lifecycle = "offline".into();
        } else if w.git_readiness == "ready"
            && !w.lifecycle.starts_with("eject_")
            && w.lifecycle != "removing"
        {
            if let Err(error) = verify_registration(c, w) {
                let missing = missing_entry(&w.git_admin_dir)
                    .and_then(|admin_missing| Ok(admin_missing || missing_entry(&w.path)?));
                let (phase, reason) = match missing {
                    Ok(true) => ("registration_missing", format!("{error:#}")),
                    Ok(false) => ("registration_changed", format!("{error:#}")),
                    Err(inspect) => (
                        "registration_unavailable",
                        format!("{error:#}. {inspect:#}"),
                    ),
                };
                w.lifecycle = phase.into();
                w.git_readiness = "unavailable".into();
                w.environment_readiness = "unavailable".into();
                w.degraded_reason = Some(reason);
                continue;
            }
        }
        if w.environment_readiness == "ready"
            && (environment::current_key(&c.common_dir, &w.path)
                .ok()
                .as_ref()
                != w.input_key.as_ref()
                || !environment::outputs_present(&c.common_dir, &w.path).unwrap_or(false))
        {
            w.environment_readiness = "stale".into();
        }
    }
    Ok(list)
}
pub fn deep_check(c: &GitContext, w: &WorkspaceHandle) -> Result<()> {
    let _lock = exclusive(c, &w.path)?;
    lifecycle::health(c, w)?;
    if let Some(key) = &w.source_snapshot {
        worktree::verify_source(&c.common_dir, key)?;
    }
    output(c.at(&w.path).args(["ls-files", "--stage", "-z"]))?;
    if w.environment_readiness == "ready" {
        environment::verify_outputs(&c.common_dir, &w.path)?;
    }
    Ok(())
}

pub fn recover_offline_cwd(cwd: &Path) -> Result<bool> {
    let marker = cwd.ancestors().find(|p| {
        fs::read(p.join(".git")).is_ok_and(|b| b.starts_with(b"gitdir: cowtree-offline-"))
    });
    let Some(target) = marker else {
        return Ok(false);
    };
    let index = repository_index()?;
    for entry in fs::read_dir(index)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_none_or(|s| journal::checked_uuid(s).is_err())
        {
            continue;
        }
        let b = match fs::read(entry.path()) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let common = Path::new(OsStr::from_bytes(&b));
        if !common.is_dir() {
            continue;
        }
        let c = GitContext::discover(common)?;
        if c.common_dir != common {
            continue;
        }
        if let Some(w) = lookup(&c, target)? {
            let _guard = exclusive(&c, target)?;
            ensure!(
                w.backend == "overlay",
                "unexpected offline guard at {}",
                target.display()
            );
            lifecycle::health(&c, &w)?;
            return Ok(true);
        }
    }
    bail!(
        "CWT_RECOVERY_REQUIRED unknown offline workspace {}",
        target.display()
    )
}

pub(crate) fn record_agent(c: &GitContext, created: &WorkspaceHandle, session: &str) -> Result<()> {
    let _guard = exclusive(c, &created.path)?;
    let w = require(c, &created.path)?;
    ensure!(
        w.workspace_id == created.workspace_id && w.generation == created.generation,
        "workspace changed since agent allocation"
    );
    verify_registration(c, &w)?;
    let owner = serde_json::json!({"session": session, "workspace_id": w.workspace_id, "generation": w.generation});
    let path = w.git_admin_dir.join("cowtree-agent");
    if path.try_exists()? {
        ensure!(
            journal::read::<serde_json::Value>(&path)? == owner,
            "workspace belongs to a different agent allocation"
        );
    } else {
        journal::save(&path, &owner)?;
    }
    Ok(())
}

pub fn mark_ephemeral(c: &GitContext, created: &WorkspaceHandle) -> Result<WorkspaceHandle> {
    let _lock = exclusive(c, &created.path)?;
    let mut w = require(c, &created.path)?;
    ensure!(
        created.workspace_id == w.workspace_id
            && created.generation == w.generation
            && w.lifecycle == "ready",
        "workspace changed since allocation"
    );
    w.ephemeral = true;
    stage(c, &mut w, "ready", &())?;
    Ok(w)
}
