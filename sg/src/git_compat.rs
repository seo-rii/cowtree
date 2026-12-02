//! The opt-in `git` entry point. Git retains branch resolution and all
//! commands outside the managed subset. Arguments stay in their native encoding.
use crate::engine::{self, CreateRequest};
use crate::git_runner::{exit_code, foreign_environment, save_original, GitContext, GitRunner};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn add_path(argv: &[OsString]) -> Option<PathBuf> {
    add_operands(argv).map(|(path, _)| PathBuf::from(path))
}

/// Git decides implicit branches. An explicit start point, or HEAD for a
/// detached/new-branch request, can be checked before registering the path.
pub(crate) fn add_operands(argv: &[OsString]) -> Option<(&OsStr, Option<&OsStr>)> {
    let mut head_default = false;
    let mut positional = Vec::new();
    let mut options = true;
    let mut args = argv.iter();
    while let Some(arg) = args.next() {
        match arg.as_bytes() {
            b"--" if options => options = false,
            b"-b" if options => {
                args.next()?;
                head_default = true;
            }
            b"--detach" | b"-d" if options => head_default = true,
            value if options && value.starts_with(b"-") => return None,
            _ => positional.push(arg),
        }
    }
    if !(1..=2).contains(&positional.len()) || positional[0].is_empty() {
        return None;
    }
    let start = positional
        .get(1)
        .map(|s| s.as_os_str())
        .or_else(|| head_default.then(|| OsStr::new("HEAD")));
    Some((positional[0], start))
}

/// A hint for source inspection only. Git still decides which branch to
/// register; remote inference and refs changing after planning are checked
/// against the actual registered HEAD before any files are materialized.
pub(crate) fn checkout_start(c: &GitContext, args: &[OsString]) -> Result<Option<OsString>> {
    let (path, start) = add_operands(args).context("unsupported add operands")?;
    if let Some(start) = start {
        return Ok(Some(start.to_owned()));
    }
    let Some(name) = Path::new(path).file_name() else {
        return Ok(None);
    };
    let mut local = OsString::from("refs/heads/");
    local.push(name);
    let exists = c
        .command()
        .args(["show-ref", "--verify", "--quiet"])
        .arg(&local)
        .status()?;
    if exists.success() {
        return Ok(Some(local));
    }
    let guess = c
        .command()
        .args([
            "config",
            "--type=bool",
            "--default=false",
            "--get",
            "worktree.guessRemote",
        ])
        .output()?;
    if exists.code() == Some(1) && guess.status.success() && guess.stdout == b"false\n" {
        return Ok(Some("HEAD".into()));
    }
    Ok(None)
}

struct Invocation {
    cwd: PathBuf,
    config: Vec<OsString>,
    // Options that must only be used to find the repository the caller selected.
    selectors: Vec<OsString>,
    command: usize,
    supported: bool,
    unknown_option: bool,
}

fn invocation(original: &Path, args: &[OsString]) -> Option<Invocation> {
    let mut cwd = original.to_owned();
    let mut config = Vec::new();
    let mut selectors = Vec::new();
    let mut i = 0;
    let mut supported = !foreign_environment();
    let mut unknown_option = false;
    while let Some(arg) = args.get(i) {
        match arg.as_bytes() {
            b"-C" => {
                let dir = args.get(i + 1)?;
                // Git treats -C "" as retaining the current working directory.
                if !dir.is_empty() {
                    cwd = cwd.join(dir).canonicalize().ok()?;
                }
                i += 1;
            }
            b"-c" | b"--config-env" => {
                config.extend([arg.clone(), args.get(i + 1)?.clone()]);
                i += 1;
            }
            value if value.starts_with(b"--config-env=") => config.push(arg.clone()),
            b"--git-dir" | b"--work-tree" | b"--namespace" => {
                supported = false;
                selectors.extend([arg.clone(), args.get(i + 1)?.clone()]);
                i += 1;
            }
            b"--" => {
                // Some Git versions reject a top-level boundary. Let Git parse
                // it during discovery and preserve the arguments on passthrough.
                supported = false;
                selectors.push(arg.clone());
                i += 1;
                break;
            }
            b"--bare"
            | b"--no-pager"
            | b"-P"
            | b"--paginate"
            | b"-p"
            | b"--no-replace-objects"
            | b"--literal-pathspecs"
            | b"--glob-pathspecs"
            | b"--noglob-pathspecs"
            | b"--icase-pathspecs"
            | b"--no-optional-locks"
            | b"--no-lazy-fetch"
            | b"--no-advice" => {
                supported = false;
                selectors.push(arg.clone());
            }
            bytes
                if [
                    b"--git-dir=".as_slice(),
                    b"--work-tree=",
                    b"--namespace=",
                    b"--exec-path=",
                ]
                .iter()
                .any(|prefix| bytes.starts_with(prefix)) =>
            {
                supported = false;
                selectors.push(arg.clone());
            }
            bytes if bytes.starts_with(b"-") => {
                unknown_option = true;
                supported = false;
                selectors.push(arg.clone());
            }
            _ => break,
        }
        i += 1;
    }
    Some(Invocation {
        cwd,
        config,
        selectors,
        command: i,
        supported,
        unknown_option,
    })
}

fn registered_target(
    ctx: &GitContext,
    selectors: &[OsString],
    arg: &OsStr,
) -> Result<Option<PathBuf>> {
    let output = ctx
        .command()
        .args(selectors)
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()?;
    ensure!(
        output.status.success(),
        "CWT_RECOVERY_REQUIRED: could not inspect Git's worktree registrations"
    );
    let case = ctx
        .command()
        .args(selectors)
        .args([
            "config",
            "--type=bool",
            "--default=false",
            "--get",
            "core.ignoreCase",
        ])
        .output()?;
    ensure!(
        case.status.success(),
        "cannot read Git's path comparison setting"
    );
    let same = |a: &[u8], b: &[u8]| {
        if case.stdout == b"true\n" {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    let paths = output
        .stdout
        .split(|&byte| byte == 0)
        .filter_map(|line| line.strip_prefix(b"worktree "));
    let suffix = arg.as_bytes();
    // Git first compares the exact spelling of a unique suffix, including
    // repeated separators, dots and trailing slashes, before resolving links.
    let mut matches = paths.clone().filter(|path| {
        !suffix.is_empty()
            && path.len().checked_sub(suffix.len()).is_some_and(|start| {
                (start == 0 || path[start - 1] == b'/') && same(&path[start..], suffix)
            })
    });
    let selected = match (matches.next(), matches.next()) {
        (Some(path), None) => Some(PathBuf::from(OsStr::from_bytes(path))),
        _ => {
            // Use Git's realpath rules, including dangling symlinks, missing
            // final components, and the difference between "dir" and "dir/".
            let path = ctx
                .command()
                .arg("--git-dir")
                .arg(&ctx.common_dir)
                .arg("--work-tree")
                .arg(arg)
                .args(["rev-parse", "--show-toplevel"])
                .output()?;
            if !path.status.success() {
                return Ok(None);
            }
            let explicit = path
                .stdout
                .strip_suffix(b"\n")
                .context("invalid Git worktree path")?;
            paths
                .map(|bytes| Path::new(OsStr::from_bytes(bytes)))
                .find(|path| {
                    let registered = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                    same(registered.as_os_str().as_bytes(), explicit)
                })
                .map(Path::to_owned)
        }
    };
    if let Some(path) = selected {
        if engine::managed(ctx, &path)? {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn passthrough(git: &GitRunner, cwd: &Path, args: &[OsString]) -> Result<i32> {
    Err(git.command(cwd).args(args).arg0("git").exec())
        .with_context(|| format!("exec original Git at {}", git.path.display()))
}

fn mutating_target(
    ctx: &GitContext,
    selectors: &[OsString],
    verb: &OsStr,
    args: &[OsString],
    supported: bool,
) -> Result<Option<i32>> {
    let mut positional = Vec::new();
    let mut options = true;
    let mut plain = supported;
    let mut reason = "";
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_bytes() {
            b"--" if options => options = false,
            b"--reason" if options && verb == "lock" => {
                if let Some(value) = args.next().and_then(|v| v.to_str()) {
                    reason = value;
                } else {
                    plain = false;
                }
            }
            bytes if options && verb == "lock" && bytes.starts_with(b"--reason=") => {
                if let Ok(value) = std::str::from_utf8(&bytes[b"--reason=".len()..]) {
                    reason = value;
                } else {
                    plain = false;
                }
            }
            value if options && value.starts_with(b"-") => plain = false,
            _ => positional.push(arg),
        }
    }
    // Even an unrecognized modifier can acquire meaning in a newer Git.
    // Check every operand before allowing such an invocation to reach Git.
    for (index, arg) in positional.iter().enumerate() {
        if let Some(path) = registered_target(ctx, selectors, arg)? {
            if plain && index == 0 && positional.len() == 1 {
                match verb.as_bytes() {
                    b"remove" => {
                        let report = engine::remove_path(ctx, &path)?;
                        eprintln!(
                            "cowtree: retained files at {:?} and Git registration at {:?}",
                            report.retained_files, report.retained_registration
                        );
                    }
                    b"lock" => {
                        engine::set_user_lock(ctx, &path, Some(reason))?;
                    }
                    b"unlock" => {
                        engine::set_user_lock(ctx, &path, None)?;
                    }
                    _ => bail!(
                        "moving a managed workspace requires cowtree eject {}",
                        path.display()
                    ),
                }
                return Ok(Some(0));
            }
            bail!("cowtree preserves managed workspace {}: this git worktree {} invocation is unsupported", path.display(), verb.to_string_lossy());
        }
    }
    Ok(None)
}

/// Reconcile only known, mutating requests. Git owns help, previews and
/// validation of unsupported arguments, all of which may be called offline.
fn mutating_prune(args: &[OsString]) -> bool {
    let mut dry_run = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let bytes = arg.as_bytes();
        if bytes == b"--" {
            return !dry_run && iter.next().is_none();
        }
        if let Some(long) = bytes.strip_prefix(b"--") {
            if b"dry-run".starts_with(long) {
                dry_run = true;
            } else if long.starts_with(b"no-d") && b"no-dry-run".starts_with(long) {
                dry_run = false;
            } else if b"verbose".starts_with(long)
                || (long.starts_with(b"no-v") && b"no-verbose".starts_with(long))
            {
                continue;
            } else {
                let name = long.split(|&byte| byte == b'=').next().unwrap_or_default();
                if name.is_empty() || !b"expire".starts_with(name) {
                    return false;
                }
                if name == long && iter.next().is_none() {
                    return false;
                }
            }
        } else if let Some(short) = bytes.strip_prefix(b"-") {
            if short.is_empty() || !short.iter().all(|b| matches!(b, b'n' | b'v')) {
                return false;
            }
            dry_run |= short.contains(&b'n');
        } else {
            return false;
        }
    }
    !dry_run
}

pub fn dispatch(args: &[OsString]) -> Result<i32> {
    let git = GitRunner::locate()?;
    let cwd = env::current_dir()?;
    let pass = || passthrough(&git, &cwd, args);
    let Some(call) = invocation(&cwd, args) else {
        return pass();
    };
    // Top-level informational flags never operate on a workspace.
    let Some(subcommand) = args.get(call.command) else {
        return pass();
    };
    if subcommand == "worktree"
        && args[call.command + 1..]
            .split_first()
            .is_some_and(|(verb, rest)| verb == "prune" && !mutating_prune(rest))
    {
        return pass();
    }
    let mutation = args[call.command..].windows(2).any(|pair| {
        pair[0] == "worktree"
            && matches!(
                pair[1].as_bytes(),
                b"remove" | b"move" | b"lock" | b"unlock" | b"prune" | b"repair"
            )
    });
    if call.unknown_option && mutation && subcommand != "worktree" {
        bail!("cannot identify the worktree selected by these Git global options; rerun the worktree operation with -C");
    }
    let runner = git.clone().configured(call.config);
    let discover = || GitContext::discover_dirs(runner.clone(), &call.cwd, &call.selectors);
    let (ctx, admin) = match discover() {
        Ok(ctx) => ctx,
        Err(_) if call.supported && engine::recover_offline_cwd(&call.cwd)? => discover()?,
        Err(_) if !call.supported && mutation => bail!(
            "cannot verify managed worktree ownership with these Git options; rerun the worktree operation with -C"
        ),
        Err(_) => return pass(),
    };
    match fs::metadata(ctx.common_dir.join("cowtree")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return pass(),
        Err(error) => return Err(error).context("inspect cowtree repository state"),
        Ok(_) => {}
    }
    ctx.git.scoped(|| {
        if subcommand != "worktree" {
            if call.supported {
                engine::recover_entry_at(&ctx, &admin)?;
            }
            return pass();
        }
        let Some((verb, operands)) = args[call.command + 1..].split_first() else {
            return pass();
        };
        match verb.as_bytes() {
            b"add" if call.supported && engine::enabled(&ctx) => {
                let Some((path, start)) = add_operands(operands) else {
                    return pass();
                };
                // Newer Git can infer --orphan when no starting commit
                // exists. Only Git can register and populate an unborn HEAD.
                if start.is_none_or(|s| s == "HEAD")
                    && !ctx
                        .command()
                        .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
                        .output()?
                        .status
                        .success()
                {
                    return pass();
                }
                let request = CreateRequest {
                    args: operands.to_vec(),
                    path: PathBuf::from(path),
                    level: engine::default_level(&ctx)?,
                };
                engine::apply_create(engine::plan_create(&ctx, request)?, &())?;
                Ok(0)
            }
            b"remove" | b"move" | b"lock" | b"unlock" => {
                match mutating_target(&ctx, &call.selectors, verb, operands, call.supported)? {
                    Some(code) => Ok(code),
                    None => pass(),
                }
            }
            b"prune" => {
                ensure!(
                    call.supported,
                    "cowtree needs the repository's default Git context to reconcile before prune"
                );
                engine::reconcile(&ctx)?;
                pass()
            }
            b"repair" if call.supported => {
                let status = git.command(&cwd).args(args).status()?;
                if status.success() {
                    engine::reconcile(&ctx)?;
                }
                Ok(exit_code(status))
            }
            _ => pass(),
        }
    })
}

fn path_tool(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|p| p.join(name))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

pub fn doctor(cwd: &Path) -> Result<Value> {
    let git = GitRunner::locate()?;
    let version = git.command(cwd).arg("--version").output()?;
    ensure!(
        version.status.success(),
        "cannot run original Git {}",
        git.path.display()
    );
    let ctx = GitContext::discover(cwd).ok();
    let (backend, reason) = match ctx.as_ref() {
        Some(_) => match crate::commands::worktree::registered_backend(
            cwd,
            &cwd.join(".cowtree-probe-target"),
        ) {
            Ok(backend) => (Some(backend), None),
            Err(error) => (None, Some(error.to_string())),
        },
        None => (
            None,
            Some("run doctor inside the repository to probe its volume".into()),
        ),
    };
    let shell_git = path_tool("git");
    let current = env::current_exe()?.canonicalize()?;
    let user_service_available = path_tool("systemctl").is_some_and(|tool| {
        Command::new(tool)
            .current_dir(cwd)
            .args(["--user", "show", "--property=Version", "--value"])
            .output()
            .is_ok_and(|out| out.status.success())
    });
    Ok(json!({
        "schema": 1, "original_git": git.path.to_string_lossy(),
        "git_version": String::from_utf8_lossy(&version.stdout).trim_end(),
        "shell_git": shell_git.as_ref().map(|p| p.to_string_lossy()),
        "shell_uses_shim": shell_git.as_ref().and_then(|p| p.canonicalize().ok()) == Some(current),
        "user_service_available": user_service_available, "backend": backend,
        "degraded_reason": reason, "repo_enabled": ctx.as_ref().is_some_and(engine::enabled)
    }))
}

pub fn setup(git: Option<&Path>, shim_dir: Option<&Path>) -> Result<Value> {
    let cwd = env::current_dir()?;
    let exe = env::current_exe()?.canonicalize()?;
    let shim_path = shim_dir.map(|dir| cwd.join(dir).join("git"));
    if let Some(path) = shim_path.as_ref() {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_symlink() && path.canonicalize().ok().as_ref() == Some(&exe) => (),
            Ok(_) => bail!(
                "cannot install shim at {}; choose a directory without another git executable",
                path.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e).context("inspect requested shim path"),
        }
    }
    let original = save_original(git)?;
    if let Some(path) = shim_path.as_ref() {
        fs::create_dir_all(path.parent().context("shim path has no parent")?)?;
        ensure!(path != &original.path, "refusing to replace original Git");
        match symlink(&exe, path) {
            Ok(()) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink())
                    && path.canonicalize().ok().as_ref() == Some(&exe) => {}
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                    "cannot install shim at {}; choose a directory without another git executable",
                    path.display()
                )
                })
            }
        }
    }
    let mut info = doctor(&cwd)?;
    info["ide_git_executable"] = json!(shim_path.as_ref().map(|p| p.to_string_lossy()));
    Ok(info)
}
