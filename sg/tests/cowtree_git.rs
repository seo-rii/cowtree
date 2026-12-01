//! Native Git differential and user-entry tests. Every test owns its Git config,
//! HOME, shim directory and checkout and uses the locally installed Git binary.
#![cfg(unix)]
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output};

#[path = "git_cases/differential.rs"]
mod differential;
#[path = "git_cases/integrity.rs"]
mod integrity;
#[path = "git_cases/recipes.rs"]
mod recipes;

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    original: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("cowtree-git-{}", uuid::Uuid::new_v4()));
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let original = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|p| p.join("git"))
            .find(|p| p.is_file())
            .unwrap()
            .canonicalize()
            .unwrap();
        let f = Self {
            root,
            repo,
            original,
        };
        f.git(["init", "-q", "-b", "main"]);
        fs::write(f.repo.join("tracked"), b"first\n").unwrap();
        fs::write(f.repo.join("run-me"), b"run\n").unwrap();
        fs::set_permissions(f.repo.join("run-me"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("tracked", f.repo.join("relative-link")).unwrap();
        f.git(["add", "."]);
        f.git(["commit", "-qm", "seed"]);
        f
    }
    fn cmd(&self, program: impl AsRef<OsStr>) -> Command {
        let mut c = Command::new(program);
        c.current_dir(&self.repo)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &self.root)
            .env("TMPDIR", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
        c
    }
    fn git<I, S>(&self, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        ok(self.cmd(&self.original).args(args))
    }
    fn configure(&self) {
        ok(self
            .cmd(env!("CARGO_BIN_EXE_cowtree"))
            .arg("setup")
            .arg("--git")
            .arg(&self.original)
            .arg("--shim-dir")
            .arg(self.root.join("bin")));
        ok(self.cmd(env!("CARGO_BIN_EXE_cowtree")).arg("enable"));
    }
    fn shim(&self) -> Command {
        self.cmd(self.root.join("bin/git"))
    }
}

fn ok(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[test]
fn native_passthrough_preserves_bytes_globals_and_status() {
    let f = Fixture::new();
    f.configure();
    let file = OsString::from_vec(vec![b' ', b'x', 0xfe]);
    fs::write(f.repo.join(&file), b"new").unwrap();
    for args in [
        vec!["status", "--porcelain", "-z"],
        vec!["-c", "test.value=fine", "config", "--get", "test.value"],
        vec!["worktree", "list", "--porcelain", "-z"],
        vec!["rev-parse", "--verify", "refs/heads/no-such-branch"],
    ] {
        let native = f.cmd(&f.original).args(&args).output().unwrap();
        let shim = f.shim().args(&args).output().unwrap();
        assert_eq!(
            (native.status.code(), native.stdout, native.stderr),
            (shim.status.code(), shim.stdout, shim.stderr),
            "{args:?}"
        );
    }
}

#[test]
fn managed_checkout_matches_git_with_non_utf8_path_and_hook_configuration() {
    let f = Fixture::new();
    f.configure();
    let hooks = f.root.join("hooks");
    fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    fs::write(
        &hook,
        b"#!/bin/sh\nprintf '%s %s %s\\n' \"$1\" \"$2\" \"$3\" >> hooks-ran\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let native_path = f.root.join("native");
    let managed_path = f.root.join(OsString::from_vec(vec![b'w', 0xfa, b' ']));
    let flag = "--config-env=core.hooksPath=CWT_TEST_HOOKS";
    ok(f.cmd(&f.original)
        .env("CWT_TEST_HOOKS", &hooks)
        .args([flag, "worktree", "add", "--detach", "--"])
        .arg(&native_path)
        .arg("HEAD"));
    ok(f.shim()
        .current_dir(&f.root)
        .env("CWT_TEST_HOOKS", &hooks)
        .args([
            "-C", "repo", "-C", ".", flag, "worktree", "add", "--detach", "--",
        ])
        .arg(&managed_path)
        .arg("HEAD"));
    for args in [
        vec!["rev-parse", "HEAD"],
        vec!["ls-files", "--stage", "-z"],
        vec!["status", "--porcelain", "-z"],
    ] {
        let native = ok(f.cmd(&f.original).current_dir(&native_path).args(&args));
        let managed = ok(f.cmd(&f.original).current_dir(&managed_path).args(&args));
        assert_eq!(native.stdout, managed.stdout, "{args:?}");
    }
    for file in ["tracked", "run-me", "hooks-ran"] {
        assert_eq!(
            fs::read(native_path.join(file)).unwrap(),
            fs::read(managed_path.join(file)).unwrap()
        );
    }
    assert_eq!(
        fs::read_link(native_path.join("relative-link")).unwrap(),
        fs::read_link(managed_path.join("relative-link")).unwrap()
    );
    assert_eq!(
        fs::metadata(native_path.join("run-me"))
            .unwrap()
            .permissions()
            .mode(),
        fs::metadata(managed_path.join("run-me"))
            .unwrap()
            .permissions()
            .mode()
    );
    assert!(
        f.repo
            .join(".git/cowtree/workspaces")
            .read_dir()
            .unwrap()
            .count()
            == 1
    );
}

#[test]
fn unsupported_creation_is_native_and_forced_shorthand_removal_preserves_managed_data() {
    let f = Fixture::new();
    f.configure();
    ok(f.shim().args([
        "worktree",
        "add",
        "--no-checkout",
        "-b",
        "native",
        "../native",
    ]));
    assert!(!f.root.join("native/tracked").exists());
    ok(f.shim()
        .args(["worktree", "remove", "--force", "../native"]));
    ok(f.shim()
        .args(["worktree", "add", "-b", "feature/name", "../kept", "HEAD"]));
    fs::write(f.root.join("kept/tracked"), "keep\n").unwrap();
    for args in [
        vec!["worktree", "remove", "-ff", "kept"],
        vec!["--no-pager", "worktree", "remove", "--force", "kept"],
        vec!["--git-dir=.git", "worktree", "remove", "--force", "kept"],
        vec!["worktree", "move", "kept", "../moved"],
    ] {
        let out = f.shim().args(&args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert_eq!(fs::read(f.root.join("kept/tracked")).unwrap(), b"keep\n");
    }
}

#[test]
fn setup_refuses_existing_git_and_detects_a_replaced_original() {
    let f = Fixture::new();
    let native = f.root.join("native-git");
    fs::copy(&f.original, &native).unwrap();
    let bin = f.root.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("git"), "existing").unwrap();
    let mut c = f.cmd(env!("CARGO_BIN_EXE_cowtree"));
    let out = c
        .arg("setup")
        .arg("--git")
        .arg(&native)
        .arg("--shim-dir")
        .arg(&bin)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(fs::read(bin.join("git")).unwrap(), b"existing");
    fs::remove_file(bin.join("git")).unwrap();
    ok(f.cmd(env!("CARGO_BIN_EXE_cowtree"))
        .arg("setup")
        .arg("--git")
        .arg(&native)
        .arg("--shim-dir")
        .arg(&bin));
    fs::write(&native, b"#!/bin/sh\necho fake\n").unwrap();
    let out = f.shim().arg("--version").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Git binary"));
}

#[test]
fn sha256_bare_repository_with_v4_index_matches_native_and_honors_user_locks() {
    let f = Fixture::new();
    f.configure();
    let seed = f.root.join("sha256");
    let initialized = f
        .cmd(&f.original)
        .args(["init", "-q", "--object-format=sha256", "-b", "main"])
        .arg(&seed)
        .output()
        .unwrap();
    if !initialized.status.success() {
        eprintln!(
            "installed Git does not support SHA-256 repositories: {}",
            String::from_utf8_lossy(&initialized.stderr)
        );
        return;
    }
    for i in 0..8 {
        fs::write(
            seed.join(format!("shared-prefix-{i}")),
            format!("line {i}\n"),
        )
        .unwrap();
    }
    ok(f.cmd(&f.original).current_dir(&seed).args(["add", "."]));
    ok(f.cmd(&f.original)
        .current_dir(&seed)
        .args(["commit", "-qm", "seed"]));
    let bare = f.root.join("storage.git");
    ok(f.cmd(&f.original)
        .args(["clone", "-q", "--bare"])
        .arg(&seed)
        .arg(&bare));
    let native = f.root.join("sha-native");
    let managed = f.root.join("sha-managed");
    ok(f.cmd(&f.original)
        .current_dir(&bare)
        .args(["config", "index.version", "4"]));
    ok(f.cmd(env!("CARGO_BIN_EXE_cowtree"))
        .current_dir(&bare)
        .arg("enable"));
    ok(f.cmd(&f.original)
        .current_dir(&bare)
        .args(["worktree", "add", "--detach"])
        .arg(&native)
        .arg("HEAD"));
    ok(f.shim()
        .current_dir(&bare)
        .args(["worktree", "add", "--detach"])
        .arg(&managed)
        .arg("HEAD"));
    for args in [
        vec!["rev-parse", "HEAD"],
        vec!["ls-files", "--stage", "-z"],
        vec!["status", "--porcelain", "-z"],
    ] {
        assert_eq!(
            ok(f.cmd(&f.original).current_dir(&native).args(&args)).stdout,
            ok(f.cmd(&f.original).current_dir(&managed).args(&args)).stdout
        );
    }
    for wt in [&native, &managed] {
        let out = ok(f
            .cmd(&f.original)
            .current_dir(wt)
            .args(["rev-parse", "--absolute-git-dir"]));
        let index = fs::read(
            PathBuf::from(std::str::from_utf8(&out.stdout).unwrap().trim_end()).join("index"),
        )
        .unwrap();
        assert_eq!(&index[..8], b"DIRC\0\0\0\x04");
    }
    ok(f.shim().current_dir(&bare).args([
        "worktree",
        "lock",
        "--reason",
        "peer review",
        "sha-managed",
    ]));
    let locked = f
        .shim()
        .current_dir(&bare)
        .args(["worktree", "remove", "sha-managed"])
        .output()
        .unwrap();
    assert!(!locked.status.success());
    assert!(managed.join("shared-prefix-2").exists());
    ok(f.shim()
        .current_dir(&bare)
        .args(["worktree", "unlock", "sha-managed"]));
    let removed = ok(f
        .shim()
        .current_dir(&bare)
        .args(["worktree", "remove", "sha-managed"]));
    assert!(String::from_utf8_lossy(&removed.stderr).contains("retained files"));
    assert!(!managed.exists());
}

#[test]
fn branch_guess_and_duplicate_error_use_gits_own_resolution() {
    let f = Fixture::new();
    f.configure();
    let donor = f.root.join("upstream.git");
    ok(f.cmd(&f.original)
        .args(["clone", "-q", "--bare", "."])
        .arg(&donor));
    ok(f.cmd(&f.original)
        .current_dir(&donor)
        .args(["branch", "topic"]));
    ok(f.cmd(&f.original)
        .args(["remote", "add", "origin"])
        .arg(&donor));
    f.git(["fetch", "-q", "origin"]);
    f.git(["config", "worktree.guessRemote", "true"]);
    ok(f.shim().args(["worktree", "add", "../topic"]));
    assert_eq!(f.git(["config", "branch.topic.remote"]).stdout, b"origin\n");
    assert_eq!(
        f.git(["config", "branch.topic.merge"]).stdout,
        b"refs/heads/topic\n"
    );
    let args = ["worktree", "add", "../duplicate", "topic"];
    let native = f.cmd(&f.original).args(args).output().unwrap();
    let shim = f.shim().args(args).output().unwrap();
    assert!(!native.status.success());
    assert_eq!(native.status.code(), shim.status.code());
    assert!(!f.root.join("duplicate").exists());
}

#[test]
fn repository_policy_selects_backend_and_requires_local_install_permission() {
    let f = Fixture::new();
    f.configure();
    let policy = f.repo.join(".cowtree.toml");
    fs::write(&policy, "version=1\n[workspace]\nreadiness='environment'\n").unwrap();
    let args = ["worktree", "add", "-b", "policy", "../policy"];
    let denied = f.shim().args(args).output().unwrap();
    assert!(!denied.status.success());
    assert!(!f.root.join("policy").exists());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("local grant"));
    ok(f.cmd(env!("CARGO_BIN_EXE_cowtree")).args([
        "add",
        "--git-only",
        "--detach",
        "../strict-git",
    ]));
    assert!(f.root.join("strict-git/tracked").is_file());
    fs::write(
        &policy,
        "version=1\n[workspace]\nreadiness='git'\nbackend='git-checkout'\n",
    )
    .unwrap();
    ok(f.shim().args(args));
    let status = ok(f
        .cmd(env!("CARGO_BIN_EXE_cowtree"))
        .args(["status", "--json", "../policy"]));
    assert!(String::from_utf8_lossy(&status.stdout).contains("git-checkout"));
    fs::remove_file(&policy).unwrap();
    symlink(f.repo.join("tracked"), &policy).unwrap();
    assert!(!f
        .shim()
        .args(["worktree", "add", "-b", "symlink", "../symlink"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(!f.root.join("symlink").exists());
}

#[test]
fn external_index_delegates_shim_creation_and_blocks_explicit_managed_mutation() {
    let f = Fixture::new();
    f.configure();
    let sentinel = f.root.join("private-index");
    fs::copy(f.repo.join(".git/index"), &sentinel).unwrap();
    let before = fs::read(&sentinel).unwrap();
    let out = f
        .cmd(env!("CARGO_BIN_EXE_cowtree"))
        .env("GIT_INDEX_FILE", &sentinel)
        .args(["add", "--git-only", "-b", "explicit", "../explicit"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!f.root.join("explicit").exists());
    assert_eq!(fs::read(&sentinel).unwrap(), before);
    ok(f.shim().env("GIT_INDEX_FILE", &sentinel).args([
        "worktree",
        "add",
        "--no-checkout",
        "-b",
        "unmanaged",
        "../unmanaged",
    ]));
    assert!(!f.root.join("unmanaged/tracked").exists());
    assert!(!f.repo.join(".git/worktrees/unmanaged/cowtree-id").exists());
}
