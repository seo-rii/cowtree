//! Resolve the user's Git once per context and keep CLI config scoped to its Git children.

use anyhow::{bail, ensure, Context, Result};
use std::cell::RefCell;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use uuid::Uuid;

#[derive(Debug)]
pub struct GitExit(pub i32);

impl fmt::Display for GitExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Git exited with status {}", self.0)
    }
}

impl std::error::Error for GitExit {}

pub fn exit_code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
}

fn config_file() -> Option<PathBuf> {
    let home = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))?;
    Some(home.join("cowtree/original-git.json"))
}

fn same_executable(path: &Path, other: &Path) -> bool {
    fs::metadata(path)
        .and_then(|p| fs::metadata(other).map(|o| p.dev() == o.dev() && p.ino() == o.ino()))
        .unwrap_or(false)
}

fn path_git() -> Result<PathBuf> {
    let current = env::current_exe()?;
    for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        let p = dir.join("git");
        if fs::metadata(&p).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
            && !same_executable(&p, &current)
        {
            return Ok(p.canonicalize()?);
        }
    }
    bail!("no original Git executable on PATH; run cowtree setup with --git /absolute/path/to/git")
}

fn binary_metadata(path: &Path) -> Result<fs::Metadata> {
    ensure!(
        path.is_absolute(),
        "the original Git must have an absolute path"
    );
    ensure!(
        !same_executable(path, &env::current_exe()?),
        "original Git resolves to cowtree itself"
    );
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .with_context(|| {
            format!(
                "open original Git at {}; rerun cowtree setup",
                path.display()
            )
        })?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.mode() & 0o111 != 0,
        "original Git is not executable at {}",
        path.display()
    );
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)?;
    let binary = matches!(
        &magic,
        b"\x7fELF"
            | b"\xcf\xfa\xed\xfe"
            | b"\xfe\xed\xfa\xcf"
            | b"\xca\xfe\xba\xbe"
            | b"\xca\xfe\xba\xbf"
    );
    ensure!(
        binary,
        "expected a Git binary at {}; rerun cowtree setup with its native executable",
        path.display()
    );
    Ok(meta)
}

fn version(path: &Path) -> Result<String> {
    let out = Command::new(path)
        .current_dir("/")
        .arg("--version")
        .output()?;
    let value = String::from_utf8(out.stdout)?.trim_end().to_owned();
    ensure!(
        out.status.success() && value.starts_with("git version "),
        "{} did not report a Git version",
        path.display()
    );
    Ok(value)
}

fn checked_bytes(value: &serde_json::Value) -> Result<OsString> {
    let bytes: Vec<u8> =
        serde_json::from_value(value.clone()).context("invalid original Git path")?;
    Ok(OsString::from_vec(bytes))
}

// Git's GIT_CONFIG_PARAMETERS encoding quotes the key and value separately.
// A key followed by an unquoted equals denotes an implicit Boolean.
fn quote_config_parameter(out: &mut Vec<u8>, value: &[u8]) {
    out.push(b'\'');
    for &byte in value {
        if matches!(byte, b'\'' | b'!') {
            out.extend_from_slice(&[b'\'', b'\\', byte, b'\'']);
        } else {
            out.push(byte);
        }
    }
    out.push(b'\'');
}

/// A private index belongs to the manager. Git must only notify the user's
/// post-index-change hooks when it writes the actual worktree index.
/// core.hooksPath controls hook files; modern Git also has configured events.
pub(crate) const PRIVATE_INDEX_CONFIG: [&str; 4] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "hook.post-index-change.enabled=false",
];

thread_local! {
    static ACTIVE: RefCell<Option<GitRunner>> = const { RefCell::new(None) };
}

#[derive(Clone, Debug)]
pub struct GitRunner {
    pub path: PathBuf,
    config: Vec<OsString>,
}

impl GitRunner {
    pub fn locate() -> Result<Self> {
        if let Some(runner) = ACTIVE.with(|slot| slot.borrow().clone()) {
            return Ok(runner);
        }
        let content = if let Some(file) = config_file() {
            match fs::read(&file) {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e).with_context(|| format!("read {}", file.display())),
            }
        } else {
            None
        };
        let path = if let Some(bytes) = content {
            let record: serde_json::Value = serde_json::from_slice(&bytes)
                .context("read original-git.json; rerun cowtree setup")?;
            ensure!(record["schema"] == 1, "unknown original Git config schema");
            let path = PathBuf::from(checked_bytes(&record["path"])?);
            let meta = binary_metadata(&path)?;
            if record["inode"].as_u64() != Some(meta.ino())
                || record["device"].as_u64() != Some(meta.dev())
                || record["mtime"].as_i64() != Some(meta.mtime())
                || record["mtime_nsec"].as_i64() != Some(meta.mtime_nsec())
                || record["length"].as_u64() != Some(meta.len())
            {
                version(&path)?;
            }
            path
        } else {
            path_git()?
        };
        Ok(Self {
            path,
            config: Vec::new(),
        })
    }

    pub fn command(&self, cwd: &Path) -> Command {
        let mut cmd = Command::new(&self.path);
        cmd.current_dir(cwd).args(&self.config);
        cmd
    }

    /// Carry -c / --config-env into a non-Git hook exactly as command-scope
    /// Git configuration, while leaving the hook free to discover another repo.
    pub(crate) fn hook_environment(&self, child: &mut Command) -> Result<()> {
        if self.config.is_empty() {
            return Ok(());
        }
        let mut parameters = env::var_os("GIT_CONFIG_PARAMETERS")
            .unwrap_or_default()
            .into_vec();
        let mut options = self.config.iter();
        while let Some(flag) = options.next() {
            let (pair, indirect) = match flag.as_bytes() {
                b"-c" => (
                    options.next().context("missing Git config")?.as_bytes(),
                    false,
                ),
                b"--config-env" => (
                    options
                        .next()
                        .context("missing config environment")?
                        .as_bytes(),
                    true,
                ),
                other => (
                    other
                        .strip_prefix(b"--config-env=")
                        .context("unknown Git config option")?,
                    true,
                ),
            };
            // Git splits -c at its first equals. --config-env uses the last
            // equals so the configuration subsection can itself contain '='.
            let (key, value) = if indirect {
                let pos = pair
                    .iter()
                    .rposition(|&b| b == b'=')
                    .context("missing Git config environment name")?;
                (
                    &pair[..pos],
                    Some(
                        env::var_os(OsStr::from_bytes(&pair[pos + 1..]))
                            .context("missing Git configuration environment variable")?,
                    ),
                )
            } else if let Some(pos) = pair.iter().position(|&b| b == b'=') {
                (
                    &pair[..pos],
                    Some(OsString::from_vec(pair[pos + 1..].to_owned())),
                )
            } else {
                (pair, None)
            };
            if !parameters.is_empty() {
                parameters.push(b' ');
            }
            quote_config_parameter(&mut parameters, key);
            parameters.push(b'=');
            if let Some(value) = value {
                quote_config_parameter(&mut parameters, value.as_bytes());
            }
        }
        child.env("GIT_CONFIG_PARAMETERS", OsString::from_vec(parameters));
        Ok(())
    }

    pub(crate) fn configured(mut self, config: Vec<OsString>) -> Self {
        self.config.extend(config);
        self
    }

    // Legacy source and environment adapters request commands by cwd. Scope their
    // runner to this synchronous operation, including a nested operation or unwind.
    pub(crate) fn scoped<T>(&self, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<GitRunner>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE.with(|slot| slot.replace(self.0.take()));
            }
        }
        let _restore = Restore(ACTIVE.with(|slot| slot.replace(Some(self.clone()))));
        f()
    }
}

pub fn command(cwd: &Path) -> Result<Command> {
    Ok(GitRunner::locate()?.command(cwd))
}

pub(crate) fn save_original(request: Option<&Path>) -> Result<GitRunner> {
    let path = match request {
        Some(path) => {
            ensure!(
                path.is_absolute(),
                "--git requires an absolute executable path"
            );
            path.to_path_buf()
        }
        None => GitRunner::locate()?.path,
    };
    let meta = binary_metadata(&path)?;
    version(&path)?;
    let config = config_file().context("set HOME or XDG_CONFIG_HOME before setup")?;
    let directory = config.parent().unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let bytes = serde_json::to_vec(&serde_json::json!({
        "schema": 1, "path": path.as_os_str().as_bytes(), "device": meta.dev(), "inode": meta.ino(),
        "mtime": meta.mtime(), "mtime_nsec": meta.mtime_nsec(), "length": meta.len()
    }))?;
    let tmp = directory.join(format!("original-git.{}.tmp", Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, &config)?;
        fs::File::open(directory)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result?;
    Ok(GitRunner {
        path,
        config: Vec::new(),
    })
}

// Repository selectors can change what a path means after registration. They
// are understood for ownership checks but not propagated to another worktree.
pub(crate) fn foreign_environment() -> bool {
    [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_WORK_TREE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_QUARANTINE_PATH",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_INTERNAL_SUPER_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_ATTR_SOURCE",
        "GIT_CONFIG",
    ]
    .iter()
    .any(|key| env::var_os(key).is_some())
}

#[derive(Clone, Debug)]
pub struct GitContext {
    pub cwd: PathBuf,
    pub common_dir: PathBuf,
    pub git: GitRunner,
}

impl GitContext {
    pub fn discover(cwd: &Path) -> Result<Self> {
        ensure!(!foreign_environment(),
                "managed commands need the worktree's own index and repository; clear Git repository-selection environment overrides or use native Git");
        Self::from_runner(GitRunner::locate()?, cwd, &[])
    }

    pub(crate) fn from_runner(git: GitRunner, cwd: &Path, selection: &[OsString]) -> Result<Self> {
        Self::discover_dirs(git, cwd, selection).map(|(c, _)| c)
    }

    pub(crate) fn discover_dirs(
        git: GitRunner,
        cwd: &Path,
        selection: &[OsString],
    ) -> Result<(Self, PathBuf)> {
        let cwd = cwd.canonicalize()?;
        let (common, admin) = directory_pair(
            || {
                let mut cmd = git.command(&cwd);
                cmd.args(selection);
                Ok(cmd)
            },
            ["--git-common-dir", "--absolute-git-dir"],
        )?;
        Ok((
            Self {
                cwd,
                common_dir: common.canonicalize()?,
                git,
            },
            admin,
        ))
    }

    pub fn has_overrides(&self) -> bool {
        !self.git.config.is_empty()
            || ["GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"]
                .iter()
                .any(|v| env::var_os(v).is_some())
    }

    pub fn at(&self, path: &Path) -> Command {
        self.git.command(path)
    }

    pub fn command(&self) -> Command {
        self.at(&self.cwd)
    }
}

pub(crate) fn directory_pair(
    command: impl Fn() -> Result<Command>,
    names: [&str; 2],
) -> Result<(PathBuf, PathBuf)> {
    let query = |fields: &[&str]| -> Result<Vec<u8>> {
        let out = command()?
            .args(["rev-parse", "--path-format=absolute"])
            .args(fields)
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr).trim_end()
        );
        let mut bytes = out.stdout;
        ensure!(bytes.pop() == Some(b'\n'), "invalid Git directory output");
        Ok(bytes)
    };
    // Git 2.39 has no NUL-delimited rev-parse output. Read both paths in
    // one process in the common case. Separate queries preserve literal
    // newlines in either directory name.
    let pair = query(&names)?;
    let fields: Vec<_> = pair.split(|&b| b == b'\n').collect();
    Ok(match fields.as_slice() {
        [common, admin] => (
            PathBuf::from(OsStr::from_bytes(common)),
            PathBuf::from(OsStr::from_bytes(admin)),
        ),
        _ => (
            PathBuf::from(OsString::from_vec(query(&[names[0]])?)),
            PathBuf::from(OsString::from_vec(query(&[names[1]])?)),
        ),
    })
}
