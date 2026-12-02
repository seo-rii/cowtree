//! Repository declarations choose among implemented policies. Personal grants
//! for commands and local files live outside the checked-out project.
use crate::engine::{default_environment, ReadyLevel};
use crate::environment;
use crate::git_runner::GitContext;
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const CONFIG: &str = ".cowtree.toml";
const MAX_BYTES: u64 = 64 * 1024;

pub(crate) struct ProjectPolicy {
    pub level: ReadyLevel,
    /// Explicit choices use the same labels as backend probe results.
    pub backend: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    version: u32,
    #[serde(default)]
    workspace: Workspace,
    #[serde(default)]
    dependencies: Dependencies,
    #[serde(default)]
    project: Project,
    #[serde(default)]
    cleanup: Cleanup,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Workspace {
    readiness: Option<String>,
    backend: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Dependencies {
    adapter: Option<String>,
    snapshot: Option<String>,
    frozen_lockfile: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Project {
    preset: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Cleanup {
    automatic_worktree_removal: Option<String>,
    preserve_unknown_ignored: Option<bool>,
}

fn resolve(bytes: Option<&[u8]>, default_environment: bool) -> Result<ProjectPolicy> {
    let default = if default_environment {
        ReadyLevel::Environment
    } else {
        ReadyLevel::Git
    };
    let Some(bytes) = bytes else {
        return Ok(ProjectPolicy {
            level: default,
            backend: None,
        });
    };
    let text = std::str::from_utf8(bytes).context(".cowtree.toml must be UTF-8")?;
    let cfg: Settings = toml::from_str(text).map_err(|e| {
        let line = e.span().map(|r| {
            text.as_bytes()[..r.start]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1
        });
        anyhow::anyhow!(
            "invalid .cowtree.toml (line {}): {}",
            line.unwrap_or(1),
            e.message()
        )
    })?;
    ensure!(
        cfg.version == 1,
        "unsupported .cowtree.toml version {}",
        cfg.version
    );
    ensure!(
        matches!(cfg.dependencies.adapter.as_deref(), None | Some("bun")),
        "dependencies.adapter must be bun"
    );
    ensure!(
        matches!(
            cfg.dependencies.snapshot.as_deref(),
            None | Some("validated")
        ),
        "dependencies.snapshot must be validated"
    );
    ensure!(
        cfg.dependencies.frozen_lockfile != Some(false),
        "dependencies.frozen_lockfile must be true"
    );
    ensure!(
        matches!(cfg.project.preset.as_deref(), None | Some("sveltekit")),
        "project.preset must be sveltekit"
    );
    ensure!(
        matches!(
            cfg.cleanup.automatic_worktree_removal.as_deref(),
            None | Some("ephemeral-only")
        ),
        "cleanup.automatic_worktree_removal must be ephemeral-only"
    );
    ensure!(
        cfg.cleanup.preserve_unknown_ignored != Some(false),
        "cleanup.preserve_unknown_ignored must be true"
    );
    let level = match cfg.workspace.readiness.as_deref() {
        None => default,
        Some("git") => ReadyLevel::Git,
        Some("environment") => ReadyLevel::Environment,
        _ => bail!("workspace.readiness must be git or environment"),
    };
    let backend = match cfg.workspace.backend.as_deref() {
        None | Some("auto") => None,
        Some("git-checkout") => Some("git-checkout".into()),
        Some("reflink" | "cow-clone") => Some("cow-clone".into()),
        Some("fuse-overlayfs" | "overlay") => Some("overlay".into()),
        _ => bail!("workspace.backend must be auto, git-checkout, reflink or fuse-overlayfs"),
    };
    Ok(ProjectPolicy { level, backend })
}

fn worktree_settings(root: &Path) -> Result<Option<Vec<u8>>> {
    let path = root.join(CONFIG);
    let f = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("open project policy {:?}", path)),
    };
    ensure!(
        f.metadata()?.is_file(),
        ".cowtree.toml must be a regular file"
    );
    let mut bytes = Vec::new();
    f.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        ".cowtree.toml exceeds 64 KiB"
    );
    Ok(Some(bytes))
}

fn bare_settings(c: &GitContext) -> Result<Option<Vec<u8>>> {
    let head = c
        .command()
        .args(["rev-parse", "--verify", "--quiet", "HEAD^{tree}"])
        .output()?;
    if head.status.code() == Some(1) {
        return Ok(None);
    }
    ensure!(
        head.status.success(),
        "cannot resolve bare repository policy tree"
    );
    let tree = std::str::from_utf8(&head.stdout)?.trim_end();
    let listing = c
        .command()
        .args(["ls-tree", "-z", tree, "--", CONFIG])
        .output()?;
    ensure!(
        listing.status.success(),
        "cannot inspect bare repository policy"
    );
    if listing.stdout.is_empty() {
        return Ok(None);
    }
    let row = listing
        .stdout
        .split(|&b| b == b'\t')
        .next()
        .context("invalid policy entry")?;
    let row = std::str::from_utf8(row)?;
    let fields: Vec<_> = row.split(' ').collect();
    ensure!(
        fields.len() == 3 && matches!(fields[0], "100644" | "100755") && fields[1] == "blob",
        ".cowtree.toml must be a regular file"
    );
    let size = c.command().args(["cat-file", "-s", fields[2]]).output()?;
    ensure!(
        size.status.success()
            && std::str::from_utf8(&size.stdout)?
                .trim_end()
                .parse::<u64>()?
                <= MAX_BYTES,
        "cannot read .cowtree.toml within the 64 KiB limit"
    );
    let blob = c.command().args(["cat-file", "blob", fields[2]]).output()?;
    ensure!(
        blob.status.success() && blob.stdout.len() as u64 <= MAX_BYTES,
        "cannot read .cowtree.toml"
    );
    Ok(Some(blob.stdout))
}

fn read_settings(c: &GitContext) -> Result<Option<Vec<u8>>> {
    let out = c
        .command()
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    if out.status.success() {
        let root = out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout);
        worktree_settings(Path::new(OsStr::from_bytes(root)))
    } else {
        let bare = c
            .command()
            .args(["rev-parse", "--is-bare-repository"])
            .output()?;
        ensure!(
            bare.status.success() && bare.stdout == b"true\n",
            "cannot identify checkout for project policy"
        );
        bare_settings(c)
    }
}

fn policy(
    c: &GitContext,
    requested: Option<ReadyLevel>,
    previously_environment: bool,
) -> Result<ProjectPolicy> {
    let grant = environment::enabled(&c.common_dir);
    let mut plan = resolve(
        read_settings(c)?.as_deref(),
        previously_environment || default_environment(c, grant)?,
    )?;
    if let Some(level) = requested {
        plan.level = level;
    }
    ensure!(
        plan.level == ReadyLevel::Git || grant,
        "environment readiness requires a local grant; review and run cowtree enable --preset bun-sveltekit"
    );
    Ok(plan)
}

pub(crate) fn load_project(c: &GitContext) -> Result<ProjectPolicy> {
    policy(c, None, false)
}

pub(crate) fn level_for_run(c: &GitContext, previously_environment: bool) -> Result<ReadyLevel> {
    Ok(policy(c, None, previously_environment)?.level)
}

pub(crate) fn backend_for_request(c: &GitContext, level: ReadyLevel) -> Result<Option<String>> {
    if let Some(backend) = policy(c, Some(level), false)?.backend {
        return Ok(Some(backend));
    }
    Ok(crate::commands::worktree::environment_backend()?.map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_preferences_override_enabled_defaults() {
        let src = b"version=1\n[workspace]\nreadiness='environment'\nbackend='reflink'";
        let policy = resolve(Some(src), false).unwrap();
        assert_eq!(policy.level, ReadyLevel::Environment);
        assert_eq!(policy.backend.as_deref(), Some("cow-clone"));
        assert_eq!(resolve(None, true).unwrap().level, ReadyLevel::Environment);
        assert_eq!(
            resolve(Some(b"version=1\n[workspace]\nreadiness='git'"), true)
                .unwrap()
                .level,
            ReadyLevel::Git
        );
    }

    #[test]
    fn rejects_schema_changes_and_scope_expansion() {
        for bad in [
            "version=2",
            "version=1\n[local]\ncopy=['/etc/passwd']",
            "version=1\n[cleanup]\npreserve_unknown_ignored=false",
            "version=1\n[dependencies]\nfrozen_lockfile=false",
            "version=1\n[dependencies]\ncommand='custom'",
            "version=1\n[workspace]\nbackend='kernel'",
        ] {
            assert!(resolve(Some(bad.as_bytes()), true).is_err(), "{bad}");
        }
    }
}
