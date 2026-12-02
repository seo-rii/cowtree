//! Preserve the simgit entry points when a repository opts in to cowtree.
use super::registry::worktree_path_for_branch;
use super::repo::{canonical_path, default_worktree_path, git_output_common};
use super::{emit, RepoContext, WorktreeAdd, WorktreeRemove, WorktreeRun};
use crate::engine::{self, CreateRequest, GitContext, RemovePolicy};
use anyhow::{ensure, Context, Result};
use std::ffi::OsString;
use std::path::Path;

pub(super) fn add(
    repo: &RepoContext,
    cwd: &Path,
    args: &WorktreeAdd,
    json_output: bool,
) -> Result<()> {
    super::add::check_creation_args(args)?;
    let label = args
        .branch
        .clone()
        .unwrap_or_else(|| format!("detached-{}", uuid::Uuid::new_v4()));
    let path = match &args.path {
        Some(p) => p.clone(),
        None => default_worktree_path(repo, &label)?,
    };
    let mut argv = Vec::<OsString>::new();
    if args.detach {
        argv.push("--detach".into())
    } else if args.attach {
        let exists = git_output_common(
            repo,
            [
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{label}"),
            ],
        )?;
        ensure!(exists.status.success(), "branch {label} does not exist");
    } else {
        argv.extend(["-b".into(), label.clone().into()]);
    }
    argv.extend(["--".into(), path.clone().into_os_string()]);
    if args.attach {
        argv.push(label.into());
    } else if let Some(base) = &args.base {
        argv.push(base.into());
    }
    let ctx = GitContext::discover(cwd)?;
    let request = CreateRequest {
        args: argv,
        path,
        level: engine::default_level(&ctx)?,
    };
    let plan = engine::plan_create(&ctx, request)?;
    // The provider contract requires JSON string paths. Check the resolved
    // destination before allocating a branch or registering the worktree.
    let json_path = if json_output {
        Some(plan.destination.to_str().context(
            "simgit provider JSON requires a UTF-8 path; cowtree add --json supports Unix path bytes",
        )?.to_owned())
    } else {
        None
    };
    let mut w = engine::apply_create(plan, &())?;
    if args.ephemeral {
        w = engine::mark_ephemeral(&ctx, &w)?;
    }
    if let Some(path) = json_path {
        emit(
            &serde_json::json!({"path":path, "worktree":path,"branch":args.branch, "base":w.head_at_creation,
            "ephemeral":w.ephemeral,"mode":w.backend, "cleanup_token":format!("cowtree:{}:{}",w.workspace_id,w.generation)}),
        );
    } else {
        super::print_path(&w.path)?;
    }
    Ok(())
}

pub(super) fn remove_token(
    cwd: &Path,
    token: &str,
    args: &WorktreeRemove,
    json_output: bool,
) -> Result<()> {
    let (id, generation) = token
        .split_once(':')
        .context("invalid cowtree cleanup token")?;
    crate::journal::checked_uuid(id)?;
    let generation = generation.parse::<u64>()?;
    let ctx = GitContext::discover(cwd)?;
    if let Some(w) = engine::workspaces(&ctx)?
        .into_iter()
        .find(|w| w.workspace_id == id)
    {
        return remove(
            &ctx,
            &w.path,
            Some((id.into(), generation)),
            args,
            json_output,
        );
    }
    ensure!(
        !args.delete_branch && !args.commit,
        "cleanup token no longer has a live registration"
    );
    if json_output {
        emit(
            &serde_json::json!({"removed":format!("cowtree:{token}"),"already_absent":true,"branch_deleted":false,"committed":false,"commit":null}),
        );
    }
    Ok(())
}

pub(super) fn remove(
    ctx: &GitContext,
    target: &Path,
    expected_generation: Option<(String, u64)>,
    args: &WorktreeRemove,
    json_output: bool,
) -> Result<()> {
    ensure!(!args.discard_dirty && !args.commit && !args.delete_branch,"eject the managed workspace before committing, discarding or deleting branches with simgit remove");
    if json_output {
        ensure!(
            target.to_str().is_some(),
            "simgit provider JSON requires a UTF-8 path; use plain remove or cowtree remove --json"
        );
    }
    let report = engine::remove(
        ctx,
        target,
        RemovePolicy {
            expected_generation,
        },
    )?;
    eprintln!(
        "Retained files at {:?}, registration at {:?}",
        report.retained_files, report.retained_registration
    );
    if json_output {
        emit(
            &serde_json::json!({"removed":target,"already_absent":false,"branch_deleted":false,"committed":false,"commit":null}),
        );
    } else {
        super::print_path(target)?;
    }
    Ok(())
}

pub(super) fn launch(repo: &RepoContext, cwd: &Path, args: &WorktreeRun) -> Result<Option<i32>> {
    if !repo.common_git_dir.join("cowtree").is_dir() {
        return Ok(None);
    }
    let path = match (&args.branch, &args.path) {
        (Some(branch), _) => {
            let Some(path) = worktree_path_for_branch(repo, branch)? else {
                return Ok(None);
            };
            path
        }
        (None, Some(path)) => canonical_path(&cwd.join(path)),
        (None, None) => return Ok(None),
    };
    let ctx = GitContext::discover(cwd)?;
    if !engine::managed(&ctx, &path)? {
        return Ok(None);
    }
    if let (Some(branch), Some(given)) = (&args.branch, &args.path) {
        ensure!(
            canonical_path(&cwd.join(given)) == canonical_path(&path),
            "--path {} does not match the workspace registered for branch '{branch}' at {}",
            given.display(),
            path.display()
        );
    }
    ensure!(
        args.base.is_none()
            && args.sparse.is_empty()
            && !args.require_cow
            && !args.ephemeral
            && !args.persistent,
        "managed reuse accepts a workspace and command"
    );
    engine::run(&ctx, &path, &args.command).map(Some)
}
