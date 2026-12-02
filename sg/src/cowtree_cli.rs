use crate::{
    engine::{self, CreateRequest, GitContext, ReadyLevel},
    git_compat,
    git_runner::GitExit,
    journal,
};
use anyhow::{bail, ensure, Context, Result};
use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{env, fs};

#[derive(Parser)]
#[command(
    name = "cowtree",
    version,
    about = "Manage linked Git worktrees and their development environments"
)]
struct Cli {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Record the native Git binary. Optionally install a user PATH shim or repair timer.
    Setup {
        #[arg(long)]
        git: Option<PathBuf>,
        #[arg(long)]
        shim_dir: Option<PathBuf>,
        #[arg(long)]
        user_service: bool,
    },
    Enable {
        #[arg(long)]
        preset: Option<String>,
        #[arg(long = "copy-local")]
        copy_local: Vec<PathBuf>,
    },
    Disable,
    /// Remove selected user integrations after all indexed workspaces are ejected or removed.
    Uninstall {
        #[arg(long)]
        shim_dir: Option<PathBuf>,
        #[arg(long)]
        user_service: bool,
    },
    Doctor {
        #[arg(long)]
        deep: bool,
    },
    /// Supported Git worktree add arguments follow the readiness options.
    Add {
        #[arg(long)]
        ephemeral: bool,
        #[arg(long, conflicts_with = "environment")]
        git_only: bool,
        #[arg(long)]
        environment: bool,
        #[arg(num_args=1..,allow_hyphen_values=true,trailing_var_arg=true)]
        args: Vec<OsString>,
    },
    Status {
        path: Option<PathBuf>,
    },
    Prepare {
        path: PathBuf,
    },
    Run {
        path: PathBuf,
        #[arg(last=true,required=true,num_args=1..)]
        command: Vec<OsString>,
    },
    Remove {
        path: PathBuf,
    },
    Repair {
        #[arg(long)]
        all: bool,
    },
    Eject {
        path: PathBuf,
    },
    Gc,
    /// Handle a Claude Code WorktreeCreate or WorktreeRemove event on stdin.
    Hook {
        #[arg(value_parser=["claude-code"])]
        agent: String,
    },
}

fn print(value: &Value, as_json: bool) -> Result<()> {
    if as_json {
        println!("{}", serde_json::to_string(value)?)
    } else if let Some(s) = value.as_str() {
        println!("{s}")
    } else {
        println!("{}", serde_json::to_string_pretty(value)?)
    }
    Ok(())
}

fn indexed_repos(mut visit: impl FnMut(&GitContext) -> Result<Vec<Value>>) -> Result<Value> {
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|s| PathBuf::from(s).join(".local/state")))
        .context("cannot locate user state")?
        .join("cowtree/repositories");
    let mut results = vec![];
    let mut errors = vec![];
    if base.try_exists()? {
        for entry in fs::read_dir(base)? {
            let p = entry?.path();
            if p.file_name()
                .and_then(|v| v.to_str())
                .is_none_or(|s| journal::checked_uuid(s).is_err())
            {
                continue;
            }
            let bytes = match fs::read(&p) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let repo = Path::new(std::ffi::OsStr::from_bytes(&bytes));
            let result = GitContext::discover(repo).and_then(|c| {
                ensure!(c.common_dir == repo, "repository index identity changed");
                let identity: Value = journal::read(&c.common_dir.join("cowtree/repo.json"))?;
                ensure!(
                    identity["repo_id"].as_str() == p.file_name().and_then(|s| s.to_str()),
                    "repository UUID changed"
                );
                visit(&c)
            });
            match result {
                Ok(items) => results.extend(items),
                Err(e) => errors.push(format!("{}: {e:#}", repo.display())),
            }
        }
    }
    ensure!(errors.is_empty(), "{}", errors.join("\n"));
    Ok(json!(results))
}

fn unit_dir() -> Result<PathBuf> {
    Ok(env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|s| PathBuf::from(s).join(".config")))
        .context("cannot locate user configuration")?
        .join("systemd/user"))
}

const TIMER: &str = "cowtree-repair.timer";
const SERVICE: &str = "cowtree-repair.service";

fn owned_integration(path: &Path, shim: bool) -> Result<Option<(u64, u64)>> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if shim {
        ensure!(
            metadata.is_symlink() && path.canonicalize()? == env::current_exe()?.canonicalize()?,
            "unexpected shim at {:?}",
            path
        );
    } else {
        ensure!(
            metadata.is_file() && fs::read(path)?.starts_with(b"# Managed by cowtree\n"),
            "foreign unit at {}",
            path.display()
        );
    }
    Ok(Some((metadata.dev(), metadata.ino())))
}

fn check_integration(path: &Path, shim: bool, id: (u64, u64)) -> Result<()> {
    ensure!(
        owned_integration(path, shim)? == Some(id),
        "integration changed at {}",
        path.display()
    );
    Ok(())
}

fn uninstall_service() -> Result<()> {
    let dir = unit_dir()?;
    let mut units = Vec::new();
    for name in [TIMER, SERVICE] {
        let path = dir.join(name);
        if let Some(id) = owned_integration(&path, false)? {
            units.push((path, id));
        }
    }
    // Keep a link to an owned unit until the manager has acknowledged the
    // reload. A retry after unlink (or a process exit) can still finish it.
    let pending = dir.join(".cowtree-repair-reload-pending");
    let mut pending_id = owned_integration(&pending, false)?;
    if units.iter().any(|(path, _)| path.ends_with(TIMER)) {
        ensure!(
            Command::new("systemctl")
                .args(["--user", "disable", "--now", TIMER])
                .status()?
                .success(),
            "stop user timer before uninstalling"
        );
    }
    for (path, id) in &units {
        check_integration(path, false, *id)?;
    }
    if let (None, Some((path, id))) = (pending_id, units.first()) {
        fs::hard_link(path, &pending)?;
        fs::File::open(&dir)?.sync_all()?;
        pending_id = Some(*id);
    }
    if let Some(id) = pending_id {
        check_integration(&pending, false, id)?;
        for (path, id) in units {
            check_integration(&path, false, id)?;
            fs::remove_file(path)?;
        }
        fs::File::open(&dir)?.sync_all()?;
        ensure!(
            Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .status()?
                .success(),
            "reload systemd user manager"
        );
        check_integration(&pending, false, id)?;
        fs::remove_file(&pending)?;
        fs::File::open(&dir)?.sync_all()?;
    }
    Ok(())
}

fn install_service() -> Result<()> {
    let dir = unit_dir()?;
    for name in [SERVICE, TIMER] {
        owned_integration(&dir.join(name), false)?;
    }
    let exe = env::current_exe()?;
    let exe = exe
        .to_str()
        .context("systemd requires a UTF-8 executable path")?;
    ensure!(
        !exe.contains(['\n', '\r']),
        "unsupported service executable path"
    );
    let exe = exe
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    journal::write(&dir.join("cowtree-repair.service"),format!("# Managed by cowtree\n[Unit]\nDescription=Recover cowtree workspaces\n[Service]\nType=oneshot\nExecStart=\"{exe}\" repair --all\n").as_bytes())?;
    journal::write(&dir.join("cowtree-repair.timer"),b"# Managed by cowtree\n[Unit]\nDescription=Check cowtree workspaces after login\n[Timer]\nOnStartupSec=10s\nOnUnitInactiveSec=2min\n[Install]\nWantedBy=timers.target\n")?;
    for args in [
        vec!["--user", "daemon-reload"],
        vec!["--user", "enable", "--now", "cowtree-repair.timer"],
    ] {
        ensure!(
            Command::new("systemctl").args(args).status()?.success(),
            "systemd user manager unavailable; unit files retained at {}",
            dir.display()
        );
    }
    Ok(())
}

fn discover(cwd: &Path) -> Result<GitContext> {
    match GitContext::discover(cwd) {
        Err(_)
            if !crate::git_runner::foreign_environment() && engine::recover_offline_cwd(cwd)? =>
        {
            GitContext::discover(cwd)
        }
        result => result,
    }
}

// A completed record binds future deliveries to a specific workspace. Older
// releases stored just the UUID used in its directory name. That form is also
// our durable reservation until Git has assigned the workspace registration.
fn previous_hook_workspace(
    c: &GitContext,
    record: &Path,
) -> Result<Option<engine::WorkspaceHandle>> {
    let bytes = match fs::read(record) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let found = if bytes.starts_with(b"{") {
        let v: Value = serde_json::from_slice(&bytes)?;
        ensure!(v["schema"] == 1, "unsupported hook allocation record");
        let id = v["workspace_id"]
            .as_str()
            .context("missing hook workspace ID")?;
        Some(engine::allocation_by_id(c, id)?)
    } else {
        let id = std::str::from_utf8(&bytes)?;
        journal::checked_uuid(id)?;
        let basename = format!("cowtree-{id}");
        let mut matches = engine::allocation_history(c)?
            .into_iter()
            .filter(|w| w.path.file_name() == Some(basename.as_ref()));
        let w = matches.next();
        ensure!(
            matches.next().is_none(),
            "CWT_RECOVERY_REQUIRED ambiguous legacy hook allocation"
        );
        w
    };
    Ok(found.filter(|w| !engine::retired(&w.lifecycle)))
}

fn hook() -> Result<i32> {
    use sha2::{Digest, Sha256};
    let payload: Value = serde_json::from_reader(std::io::stdin().lock())?;
    let cwd = Path::new(payload["cwd"].as_str().context("missing hook cwd")?);
    let c = discover(cwd)?;
    // Claude's remove payload only names a path. A UUID in that path prevents a
    // late notification from removing a subsequent allocation for the same name.
    let session = payload["session_id"]
        .as_str()
        .context("missing hook session_id")?;
    match payload["hook_event_name"].as_str() {
        Some("WorktreeCreate") => {
            let name = payload["name"].as_str().context("missing worktree name")?;
            let key = journal::hex(&Sha256::digest(serde_json::to_vec(&(session, name))?));
            let record = c.common_dir.join("cowtree/agents").join(&key);
            let lock = journal::lock(&record.with_extension("lock"))?;
            lock.try_lock()
                .context("CWT_WORKSPACE_BUSY hook creation")?;
            ensure!(
                engine::enabled(&c),
                "enable cowtree in the hook repository first"
            );
            let w = if let Some(w) = previous_hook_workspace(&c, &record)? {
                engine::ensure_allocation_ready(&c, &w, engine::default_level(&c)?)?
            } else {
                let id = uuid::Uuid::new_v4().to_string();
                let root = engine::git_path(c.command().args(["rev-parse", "--show-toplevel"]))?;
                let path = root
                    .parent()
                    .context("checkout has no parent directory")?
                    .join(format!("cowtree-{id}"));
                journal::write(&record, id.as_bytes())?;
                let args = vec![
                    "-b".into(),
                    format!("cowtree/{id}").into(),
                    path.clone().into_os_string(),
                ];
                engine::apply_create(
                    engine::plan_create(
                        &c,
                        CreateRequest {
                            args,
                            path: path.clone(),
                            level: engine::default_level(&c)?,
                        },
                    )?,
                    &(),
                )?
            };
            engine::record_agent(&c, &w, &journal::hex(&Sha256::digest(session.as_bytes())))?;
            journal::save(
                &record,
                &json!({"schema":1, "workspace_id": w.workspace_id}),
            )?;
            println!("{}", w.path.to_str().context("agent requires UTF-8 path")?);
        }
        Some("WorktreeRemove") => {
            let p = Path::new(
                payload["worktree_path"]
                    .as_str()
                    .context("missing worktree path")?,
            );
            if let Some(w) = engine::workspaces(&c)?.into_iter().find(|w| w.path == p) {
                let owner: Value = journal::read(&w.git_admin_dir.join("cowtree-agent"))?;
                ensure!(
                    owner["session"] == journal::hex(&Sha256::digest(session.as_bytes())),
                    "session does not own workspace"
                );
                engine::remove(
                    &c,
                    p,
                    engine::RemovePolicy {
                        expected_generation: Some((
                            owner["workspace_id"]
                                .as_str()
                                .context("missing token")?
                                .into(),
                            owner["generation"].as_u64().context("missing generation")?,
                        )),
                    },
                )?;
            }
        }
        _ => bail!("unsupported hook event"),
    }
    Ok(0)
}

fn execute() -> Result<i32> {
    let mut argv = env::args_os();
    if argv
        .next()
        .as_deref()
        .and_then(|s| Path::new(s).file_name())
        == Some("git".as_ref())
    {
        return git_compat::dispatch(&argv.collect::<Vec<_>>());
    }
    let cli = Cli::parse();
    let cwd = env::current_dir()?;
    let value = match cli.action {
        Action::Setup {
            git,
            shim_dir,
            user_service,
        } => {
            let v = git_compat::setup(git.as_deref(), shim_dir.as_deref())?;
            if user_service {
                install_service()?
            }
            v
        }
        Action::Doctor { deep } => {
            let mut v = git_compat::doctor(&cwd)?;
            if deep {
                let c = discover(&cwd)?;
                for w in engine::workspaces(&c)? {
                    engine::deep_check(&c, &w)?;
                }
                v["deep"] = json!("passed");
            }
            v
        }
        Action::Repair { all: true } => indexed_repos(engine::reconcile)?,
        Action::Uninstall {
            shim_dir,
            user_service,
        } => {
            indexed_repos(|c| {
                let list = engine::workspaces(c)?;
                ensure!(
                    list.is_empty(),
                    "eject or remove the managed workspaces in {:?}",
                    c.common_dir
                );
                Ok(vec![])
            })?;
            let shim = match shim_dir {
                Some(dir) => {
                    let path = dir.join("git");
                    owned_integration(&path, true)?.map(|id| (path, id))
                }
                None => None,
            };
            if user_service {
                uninstall_service()?;
            }
            if let Some((path, id)) = shim {
                check_integration(&path, true, id)?;
                fs::remove_file(path)?;
            }
            json!("selected integrations removed")
        }
        Action::Hook { .. } => return hook(),
        other => {
            let c = discover(&cwd)?;
            match other {
                Action::Enable { preset, copy_local } => {
                    engine::enable_with_paths(&c, preset.as_deref(), &copy_local)?;
                    json!("enabled")
                }
                Action::Disable => {
                    engine::disable(&c)?;
                    json!("disabled")
                }
                Action::Add {
                    args,
                    git_only,
                    environment,
                    ephemeral,
                } => {
                    let path = git_compat::add_path(&args)
                        .context("expected [-b BRANCH | --detach] PATH [REF]")?;
                    let level = if git_only {
                        ReadyLevel::Git
                    } else if environment {
                        ReadyLevel::Environment
                    } else {
                        engine::default_level(&c)?
                    };
                    let plan = engine::plan_create(&c, CreateRequest { args, path, level })?;
                    let w = engine::apply_create(plan.with_ephemeral(ephemeral), &())?;
                    if cli.json {
                        serde_json::to_value(w)?
                    } else {
                        crate::commands::worktree::print_path(&w.path)?;
                        return Ok(0);
                    }
                }
                Action::Run { path, command } => return engine::run(&c, &path, &command),
                Action::Status { path } => {
                    serde_json::to_value(engine::status(&c, path.as_deref())?)?
                }
                Action::Prepare { path } => {
                    serde_json::to_value(engine::ensure_ready(&c, &path, ReadyLevel::Environment)?)?
                }
                Action::Remove { path } => serde_json::to_value(engine::remove_path(&c, &path)?)?,
                Action::Eject { path } => serde_json::to_value(engine::eject(&c, &path)?)?,
                Action::Gc => engine::gc(&c)?,
                Action::Repair { .. } => serde_json::to_value(engine::reconcile(&c)?)?,
                _ => unreachable!(),
            }
        }
    };
    print(&value, cli.json)?;
    Ok(0)
}
pub fn run() -> ExitCode {
    crate::restore_default_sigpipe();
    match execute() {
        Ok(s) => ExitCode::from(s as u8),
        Err(e) => {
            eprintln!("cowtree: {e:#}");
            ExitCode::from(e.downcast_ref::<GitExit>().map_or(1, |s| s.0 as u8))
        }
    }
}
