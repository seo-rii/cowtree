//! Native worktree add discovers hooks through Git, then launches them in the
//! new worktree with repository selection cleared. Invoking "git hook run"
//! inside a linked checkout instead exports that checkout's absolute GIT_DIR.
use crate::git_runner::{exit_code, GitRunner};
use anyhow::{ensure, Context, Result};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::fd::AsFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Execute each configured hook in Git's order followed by the hook file.
pub(crate) fn run(git: &GitRunner, invoking: &Path, destination: &Path, head: &str) -> Result<i32> {
    let mut programs = Vec::new();
    let config = git
        .command(invoking)
        .args(["config", "--get-regexp", "^hook\\."])
        .output()?;
    ensure!(
        config.status.success() || config.status.code() == Some(1),
        "cannot read Git hook configuration"
    );
    if config.status.success() {
        // Older versions have only the hook file. Git 2.54+ lists the hooks
        // including their effective enablement and execution order.
        let hooks = git
            .command(invoking)
            .args(["hook", "list", "-z", "--show-scope", "post-checkout"])
            .output()?;
        if hooks.status.success() {
            for entry in hooks.stdout.split(|&b| b == 0) {
                let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
                    continue;
                };
                let name = &entry[tab + 1..];
                if name.starts_with(b"disabled\t") || name.starts_with(b"event-disabled\t") {
                    continue;
                }
                let mut key = OsString::from("hook.");
                key.push(OsStr::from_bytes(name));
                key.push(".command");
                let cmd = git
                    .command(invoking)
                    .args(["config", "-z", "--get"])
                    .arg(key)
                    .output()?;
                ensure!(
                    cmd.status.success(),
                    "cannot read configured post-checkout command"
                );
                let command = cmd
                    .stdout
                    .strip_suffix(&[0])
                    .context("invalid post-checkout command")?;
                // Git's prepare_shell_cmd execs a simple program through PATH.
                // A shell is needed only for its recognized metacharacters.
                if command
                    .iter()
                    .any(|c| b"|&;<>()$`\\\"' \t\n*?[#~=%".contains(c))
                {
                    let mut script = OsString::from_vec(command.to_owned());
                    script.push(" \"$@\"");
                    let mut shell = Command::new("/bin/sh");
                    shell.arg("-c").arg(script).arg(OsStr::from_bytes(command));
                    programs.push(shell);
                } else {
                    programs.push(Command::new(OsStr::from_bytes(command)));
                }
            }
        } else {
            ensure!(
                matches!(hooks.status.code(), Some(1 | 129)),
                "cannot list post-checkout hooks"
            );
        }
    }
    let path = git
        .command(invoking)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "hooks/post-checkout",
        ])
        .output()?;
    ensure!(path.status.success(), "cannot locate post-checkout hook");
    let file = PathBuf::from(OsStr::from_bytes(
        path.stdout
            .strip_suffix(b"\n")
            .context("invalid Git hook path")?,
    ));
    match fs::metadata(&file) {
        Ok(m) if m.is_file() && m.permissions().mode() & 0o111 != 0 => {
            programs.push(Command::new(file));
        }
        Err(e)
            if e.kind() != std::io::ErrorKind::NotFound
                && e.kind() != std::io::ErrorKind::NotADirectory =>
        {
            return Err(e.into())
        }
        _ => {}
    }
    if programs.is_empty() {
        return Ok(0);
    }
    let prefix = git
        .command(invoking)
        .args(["rev-parse", "--show-prefix"])
        .output()?;
    ensure!(prefix.status.success(), "cannot determine Git hook prefix");
    let prefix = OsStr::from_bytes(
        prefix
            .stdout
            .strip_suffix(b"\n")
            .context("invalid Git hook prefix")?,
    );
    let invoke = |cmd: &mut Command| -> Result<std::io::Result<std::process::ExitStatus>> {
        git.hook_environment(cmd)?;
        let out = std::io::stderr().as_fd().try_clone_to_owned()?;
        Ok(cmd
            .current_dir(destination)
            .args([&"0".repeat(head.len()), head, "1"])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_PREFIX", prefix)
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .status())
    };
    let mut code = 0;
    for mut cmd in programs {
        let status = match invoke(&mut cmd)? {
            Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) => {
                // Match Git's fallback for executable shell hooks without #!.
                invoke(Command::new("/bin/sh").arg(cmd.get_program()))?
            }
            other => other,
        };
        match status {
            Ok(status) => code |= exit_code(status),
            Err(error) => {
                eprintln!(
                    "cannot execute post-checkout hook {:?}: {error}",
                    cmd.get_program()
                );
                return Ok(code | 1);
            }
        }
    }
    Ok(code)
}
