//! Interrupt the actual executable at a durable journal boundary. Git hooks
//! append to a file outside the worktree so replay is independently observable.
use simgit_cli::engine::{self, CreateRequest, EventSink, GitContext, ReadyLevel, WorkspaceHandle};
use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use uuid::Uuid;

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn git(p: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .current_dir(p)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{:?} {:?}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    out
}
fn fixture() -> Temp {
    let root = Temp(env::temp_dir().join(format!("cowtree-journal-{}", Uuid::new_v4())));
    fs::create_dir(&root.0).unwrap();
    let p = root.0.join("repo");
    fs::create_dir(&p).unwrap();
    git(&p, &["init", "-q"]);
    git(&p, &["config", "user.email", "fixture@example.invalid"]);
    git(&p, &["config", "user.name", "Fixture"]);
    fs::write(p.join("tracked"), b"committed").unwrap();
    fs::write(p.join(".gitignore"), "*.private\n").unwrap();
    git(&p, &["add", "."]);
    git(&p, &["commit", "-qm", "fixture"]);
    git(&p, &["config", "core.hooksPath", ".git-placeholder"]);
    let hooks = root.0.join("hooks");
    fs::create_dir(&hooks).unwrap();
    git(&p, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
    let hook = hooks.join("post-checkout");
    fs::write(
        &hook,
        b"#!/bin/sh\nprintf '%s %s %s\\n' \"$@\" >> \"$COUNTER\"\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    root
}
fn cli(root: &Temp, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cowtree"));
    cmd.current_dir(root.0.join("repo"))
        .args(args)
        .env("COUNTER", root.0.join("count"))
        .env("XDG_CONFIG_HOME", root.0.join("config"))
        .env("XDG_STATE_HOME", root.0.join("state"))
        .env("SIMGIT_POPULATE", "checkout");
    cmd
}
fn ok(out: Output) -> Output {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}
struct KillAt(String);
impl EventSink for KillAt {
    fn transition(&self, w: &WorkspaceHandle) {
        if w.lifecycle == self.0 {
            unsafe {
                libc::raise(libc::SIGKILL);
            }
        }
    }
}
#[test]
fn journal_child() {
    let Ok(phase) = env::var("COWTREE_TEST_KILL_STAGE") else {
        return;
    };
    let c = GitContext::discover(&env::current_dir().unwrap()).unwrap();
    let path = PathBuf::from("../wt");
    let args = vec![
        OsString::from("-b"),
        "feature".into(),
        path.clone().into_os_string(),
    ];
    let plan = engine::plan_create(
        &c,
        CreateRequest {
            args,
            path,
            level: if phase == "mount_requested" {
                ReadyLevel::Environment
            } else {
                ReadyLevel::Git
            },
        },
    )
    .unwrap();
    engine::apply_create(plan, &KillAt(phase)).unwrap();
    panic!("specified phase was never reached");
}
#[test]
fn interrupted_checkout_does_not_repeat_registration_or_hooks() {
    for phase in [
        "prepared",
        "git_registered",
        "materializing",
        "git_ready",
        "hook_started",
        "hook_finished",
        "ready",
    ] {
        let root = fixture();
        let out = Command::new(env::current_exe().unwrap())
            .args(["--exact", "journal_child"])
            .current_dir(root.0.join("repo"))
            .env("COUNTER", root.0.join("count"))
            .env("XDG_STATE_HOME", root.0.join("state"))
            .env("XDG_CONFIG_HOME", root.0.join("config"))
            .env("SIMGIT_POPULATE", "checkout")
            .env("COWTREE_TEST_KILL_STAGE", phase)
            .output()
            .unwrap();
        assert_eq!(
            out.status.signal(),
            Some(libc::SIGKILL),
            "{phase}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let repair = cli(&root, &["repair"]).output().unwrap();
        if phase == "hook_started" {
            assert!(String::from_utf8_lossy(&repair.stderr).contains("CWT_HOOK_OUTCOME_UNKNOWN"));
            assert!(!root.0.join("count").exists());
            assert_eq!(fs::read(root.0.join("wt/tracked")).unwrap(), b"committed");
            continue;
        }
        ok(repair);
        ok(cli(&root, &["repair"]).output().unwrap());
        if phase == "prepared" {
            assert!(!root.0.join("wt").exists());
            continue;
        }
        assert_eq!(
            fs::read_to_string(root.0.join("count"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(
            git(&root.0.join("wt"), &["branch", "--show-current"]).stdout,
            b"feature\n"
        );
    }
}
/// Run inside a private mount namespace with real FUSE and Bun. Source and
/// dependency checkout both use independent real Git worktree registrations.
#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires real Bun and fuse-overlayfs inside a disposable mount namespace"]
fn interrupted_warm_mount_replays_the_pinned_lower_and_honors_branch_policy() {
    let root = fixture();
    let repo = root.0.join("repo");
    let run = |args: &[&str]| {
        cli(&root, args)
            .env("SIMGIT_POPULATE", "overlay")
            .env("HOME", &root.0)
            .output()
            .unwrap()
    };
    fs::create_dir_all(repo.join("packages/pkg")).unwrap();
    fs::write(
        repo.join("package.json"),
        r#"{"name":"demo","workspaces":["packages/*"],"dependencies":{"pkg":"workspace:*"}}"#,
    )
    .unwrap();
    fs::write(
        repo.join("packages/pkg/package.json"),
        r#"{"name":"pkg","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(repo.join(".gitignore"), "node_modules\n").unwrap();
    ok(Command::new("bun")
        .current_dir(&repo)
        .env("HOME", &root.0)
        .args(["install", "--lockfile-only"])
        .output()
        .unwrap());
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "offline Bun workspace"]);
    ok(run(&["enable", "--preset", "bun-sveltekit"]));
    ok(run(&["add", "-b", "warm", "../warm"]));
    ok(run(&["eject", "../warm"]));
    let out = Command::new(env::current_exe().unwrap())
        .current_dir(&repo)
        .args(["--exact", "journal_child"])
        .env("COUNTER", root.0.join("count"))
        .env("HOME", &root.0)
        .env("XDG_STATE_HOME", root.0.join("state"))
        .env("XDG_CONFIG_HOME", root.0.join("config"))
        .env("SIMGIT_POPULATE", "overlay")
        .env("COWTREE_TEST_KILL_STAGE", "mount_requested")
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(libc::SIGKILL), "{out:?}");
    let before: serde_json::Value =
        serde_json::from_slice(&ok(run(&["status", "--json"])).stdout).unwrap();
    let pinned = before[0]["dependency_lower"].as_str().unwrap();
    // The invoking checkout no longer qualifies for a new pin.
    fs::write(repo.join("untracked-local"), "user data").unwrap();
    ok(run(&["repair"]));
    let after: serde_json::Value =
        serde_json::from_slice(&ok(run(&["status", "--json"])).stdout).unwrap();
    assert_eq!(after[0]["lifecycle"], "ready");
    assert_eq!(after[0]["dependency_lower"], pinned);
    let wt = root.0.join("wt");
    assert_eq!(
        wt.join("node_modules/pkg").canonicalize().unwrap(),
        wt.join("packages/pkg")
    );
    git(
        &wt,
        &["-c", "core.hooksPath=/dev/null", "switch", "-c", "docs"],
    );
    git(&wt, &["rm", "bun.lock"]);
    fs::write(
        wt.join(".cowtree.toml"),
        "version = 1\n[workspace]\nreadiness = 'git'\n",
    )
    .unwrap();
    git(&wt, &["add", ".cowtree.toml"]);
    git(&wt, &["commit", "-qm", "source-only policy"]);
    ok(run(&["run", "../wt", "--", "true"]));
    ok(run(&["eject", "../wt"]));
}

#[test]
fn retained_work_and_kernel_lease_survive_cleanup_attempts() {
    let root = fixture();
    ok(cli(&root, &["add", "-b", "feature", "../wt"])
        .output()
        .unwrap());
    let child = cli(
        &root,
        &[
            "run",
            "../wt",
            "--",
            "sh",
            "-c",
            "echo ready > ../running; while test ! -e ../exit; do sleep 0.03; done; exit 31",
        ],
    )
    .spawn()
    .unwrap();
    for _ in 0..200 {
        if root.0.join("running").is_file() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    ok(cli(&root, &["run", "../wt", "--", "true"])
        .output()
        .unwrap());
    let out = cli(&root, &["remove", "../wt"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("CWT_WORKSPACE_BUSY"));
    fs::write(root.0.join("exit"), "").unwrap();
    assert_eq!(child.wait_with_output().unwrap().status.code(), Some(31));
    let private = root.0.join("wt/secrets.private");
    fs::write(&private, "keep").unwrap();
    let out = cli(&root, &["remove", "../wt"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("CWT_UNKNOWN_IGNORED_DATA"));
    assert_eq!(fs::read(private).unwrap(), b"keep");
    ok(cli(&root, &["eject", "../wt"]).output().unwrap());
    assert_eq!(
        git(&root.0.join("wt"), &["branch", "--show-current"]).stdout,
        b"feature\n"
    );
}

#[test]
fn legacy_cleanup_tokens_cannot_retire_reused_paths() {
    let root = fixture();
    ok(cli(&root, &["enable"]).output().unwrap());
    let legacy = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_simgit"))
            .current_dir(root.0.join("repo"))
            .env("COUNTER", root.0.join("count"))
            .env("XDG_STATE_HOME", root.0.join("state"))
            .env("XDG_CONFIG_HOME", root.0.join("config"))
            .env("SIMGIT_POPULATE", "checkout")
            .args(args)
            .output()
            .unwrap()
    };
    let created: serde_json::Value = serde_json::from_slice(
        &ok(legacy(&["add", "alpha", "--path", "../same", "--json"])).stdout,
    )
    .unwrap();
    let token = created["cleanup_token"].as_str().unwrap();
    assert!(token.starts_with("cowtree:"));
    ok(legacy(&["remove", token]));
    ok(legacy(&["add", "beta", "--path", "../same"]));
    ok(legacy(&["remove", token]));
    assert_eq!(
        git(&root.0.join("same"), &["branch", "--show-current"]).stdout,
        b"beta\n"
    );
}

#[test]
fn claude_hook_replays_one_allocation_and_protects_another_session() {
    use std::io::Write;
    use std::process::Stdio;
    let root = fixture();
    ok(cli(&root, &["enable"]).output().unwrap());
    let event = |payload: serde_json::Value| {
        let mut child = cli(&root, &["hook", "claude-code"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let cwd = root.0.join("repo");
    let create = serde_json::json!({"hook_event_name":"WorktreeCreate","session_id":"s1","cwd":cwd,"name":"feature"});
    let path = String::from_utf8(ok(event(create.clone())).stdout).unwrap();
    let mut from_subdir = create.clone();
    let nested = cwd.join("src/nested");
    fs::create_dir_all(&nested).unwrap();
    from_subdir["cwd"] = serde_json::json!(nested);
    assert_eq!(path.as_bytes(), ok(event(from_subdir.clone())).stdout);
    let path = path.trim_end();
    let mut remove = serde_json::json!({"hook_event_name":"WorktreeRemove","session_id":"s2","cwd":cwd,"worktree_path":path});
    assert!(!event(remove.clone()).status.success());
    assert!(Path::new(path).join("tracked").is_file());
    remove["session_id"] = "s1".into();
    ok(cli(&root, &["disable"]).output().unwrap());
    assert!(!event(create.clone()).status.success());
    ok(event(remove.clone()));
    ok(event(remove.clone()));
    assert!(!Path::new(path).exists());
    ok(cli(&root, &["enable"]).output().unwrap());
    let second = String::from_utf8(ok(event(from_subdir)).stdout).unwrap();
    let second = Path::new(second.trim_end());
    assert_eq!(second.parent(), Some(root.0.as_path()));
    assert_ne!(second, Path::new(path));
    assert_eq!(
        Path::new(
            String::from_utf8(ok(event(create)).stdout)
                .unwrap()
                .trim_end()
        ),
        second
    );
    ok(event(remove));
    assert!(second.join("tracked").is_file());
}

fn report(root: &Temp, args: &[&str]) -> serde_json::Value {
    let out = ok(cli(root, &["--json"]).args(args).output().unwrap());
    serde_json::from_slice(&out.stdout).unwrap()
}

fn refused(root: &Temp, args: &[&str], diagnostic: &str) {
    let out = cli(root, args).output().unwrap();
    assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(diagnostic), "{args:?}: {err}");
}

fn path_in(value: &serde_json::Value, field: &str) -> PathBuf {
    PathBuf::from(value[field].as_str().unwrap())
}

#[test]
fn failed_hook_preserves_the_index_working_copy_and_failure_across_repair() {
    let root = fixture();
    fs::write(root.0.join("hooks/post-checkout"), b"#!/bin/sh\nset -e\nprintf 'hook ran\\n' >> \"$COUNTER\"\nprintf 'staged' > tracked\ngit add -- tracked\nprintf 'unstaged' > tracked\nexit 17\n").unwrap();
    let out = cli(&root, &["add", "-b", "feature", "../wt"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(17), "{out:?}");
    let wt = root.0.join("wt");
    for _ in 0..2 {
        ok(cli(&root, &["repair"]).output().unwrap());
        let w = &report(&root, &["status", "../wt"])[0];
        assert_eq!(w["lifecycle"], "hook_failed");
        assert_eq!(w["git_readiness"], "hook_failed");
        refused(
            &root,
            &["run", "../wt", "--", "touch", "should-not-run"],
            "CWT_RECOVERY_REQUIRED",
        );
        assert!(!wt.join("should-not-run").exists());
        assert_eq!(git(&wt, &["show", ":tracked"]).stdout, b"staged");
        assert_eq!(fs::read(wt.join("tracked")).unwrap(), b"unstaged");
        assert_eq!(git(&wt, &["branch", "--show-current"]).stdout, b"feature\n");
        assert_eq!(fs::read(root.0.join("count")).unwrap(), b"hook ran\n");
    }
}

#[test]
fn gc_retires_only_clean_ephemeral_work_and_keeps_separate_index_contents() {
    let root = fixture();
    let clean = report(
        &root,
        &["add", "--ephemeral", "-b", "disposable", "../clean"],
    );
    let dirty = report(&root, &["add", "--ephemeral", "-b", "edits", "../edits"]);
    let private = report(
        &root,
        &["add", "--ephemeral", "-b", "private", "../private"],
    );
    report(&root, &["add", "-b", "persistent", "../persistent"]);
    let edits = root.0.join("edits");
    fs::write(edits.join("tracked"), b"in the index").unwrap();
    git(&edits, &["add", "--", "tracked"]);
    fs::write(edits.join("tracked"), b"in the worktree").unwrap();
    let ignored = root.0.join("private/local.private");
    fs::write(&ignored, b"local database").unwrap();

    let gc = report(&root, &["gc"]);
    let retired = gc["retired"].as_array().unwrap();
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0]["workspace_id"], clean["workspace_id"]);
    assert_eq!(
        fs::read(path_in(&retired[0], "retained_files").join("tracked")).unwrap(),
        b"committed"
    );
    assert!(!root.0.join("clean").exists());
    git(
        &root.0.join("repo"),
        &["show-ref", "--verify", "refs/heads/disposable"],
    );
    let kept = gc["kept"].as_array().unwrap();
    assert_eq!(kept.len(), 2);
    for expected in [dirty, private] {
        assert!(kept
            .iter()
            .any(|v| v["workspace_id"] == expected["workspace_id"]));
    }
    assert_eq!(git(&edits, &["show", ":tracked"]).stdout, b"in the index");
    assert_eq!(fs::read(edits.join("tracked")).unwrap(), b"in the worktree");
    assert_eq!(fs::read(ignored).unwrap(), b"local database");
    assert_eq!(
        fs::read(root.0.join("persistent/tracked")).unwrap(),
        b"committed"
    );
    assert!(report(&root, &["gc"])["retired"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn detached_tip_can_be_retired_after_a_ref_is_created_for_it() {
    let root = fixture();
    let w = report(&root, &["add", "--ephemeral", "--detach", "../wt"]);
    let wt = root.0.join("wt");
    fs::write(wt.join("tracked"), b"detached commit").unwrap();
    git(&wt, &["commit", "-aqm", "private detached tip"]);
    let head = git(&wt, &["rev-parse", "HEAD"]).stdout;
    assert!(git(&wt, &["for-each-ref", "--contains=HEAD"])
        .stdout
        .is_empty());
    git(&wt, &["update-ref", "refs/worktree/keep", "HEAD"]);
    refused(&root, &["remove", "../wt"], "detached HEAD");
    let gc = report(&root, &["gc"]);
    assert_eq!(gc["kept"][0]["workspace_id"], w["workspace_id"]);
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]).stdout, head);
    git(&wt, &["branch", "saved-detached-tip"]);
    let gc = report(&root, &["gc"]);
    assert_eq!(gc["retired"][0]["workspace_id"], w["workspace_id"]);
    let repo = root.0.join("repo");
    assert_eq!(
        git(&repo, &["rev-parse", "saved-detached-tip"]).stdout,
        head
    );
    assert_eq!(
        git(&repo, &["show", "saved-detached-tip:tracked"]).stdout,
        b"detached commit"
    );
}

#[test]
fn attached_worktree_keeps_its_private_commit_reachable_through_gc() {
    let root = fixture();
    let repo = root.0.join("repo");
    git(&repo, &["config", "core.hooksPath", "/dev/null"]);
    let w = report(&root, &["add", "--ephemeral", "-b", "topic", "../wt"]);
    let wt = root.0.join("wt");
    git(&wt, &["switch", "--detach"]);
    fs::write(wt.join("tracked"), "saved work").unwrap();
    git(&wt, &["commit", "-aqm", "private work"]);
    let oid = String::from_utf8(git(&wt, &["rev-parse", "HEAD"]).stdout).unwrap();
    let oid = oid.trim();
    for ns in ["worktree", "bisect", "rewritten"] {
        git(&wt, &["update-ref", &format!("refs/{ns}/save"), oid]);
    }
    git(&wt, &["switch", "topic"]);
    for ns in ["worktree", "bisect", "rewritten"] {
        refused(&root, &["remove", "../wt"], "worktree-private ref");
        let gc = report(&root, &["gc"]);
        assert_eq!(gc["kept"][0]["workspace_id"], w["workspace_id"]);
        assert!(
            !String::from_utf8(git(&repo, &["prune", "--dry-run", "--expire=now"]).stdout)
                .unwrap()
                .contains(oid)
        );
        if ns != "rewritten" {
            git(&wt, &["update-ref", "-d", &format!("refs/{ns}/save")]);
        }
    }
    git(&repo, &["branch", "saved", oid]);
    assert_eq!(
        report(&root, &["gc"])["retired"][0]["workspace_id"],
        w["workspace_id"]
    );
    assert_eq!(git(&repo, &["show", "saved:tracked"]).stdout, b"saved work");
}

#[test]
fn reflog_only_detached_commits_keep_the_ephemeral_registration() {
    for only_old_oid in [false, true] {
        let root = fixture();
        let repo = root.0.join("repo");
        git(&repo, &["config", "core.hooksPath", "/dev/null"]);
        let w = report(&root, &["add", "--ephemeral", "-b", "topic", "../wt"]);
        let wt = root.0.join("wt");
        git(&wt, &["switch", "--detach"]);
        git(&wt, &["commit", "--allow-empty", "-qm", "detached work"]);
        let oid = String::from_utf8(git(&wt, &["rev-parse", "HEAD"]).stdout).unwrap();
        let oid = oid.trim();
        git(&wt, &["switch", "topic"]);
        if only_old_oid {
            // Remove the entry recording the commit as a new OID. The next
            // entry still protects its old OID, which reflog show omits.
            git(&wt, &["reflog", "delete", "HEAD@{1}"]);
            let shown = git(&wt, &["reflog", "show", "--format=%H", "HEAD"]);
            assert!(!String::from_utf8(shown.stdout)
                .unwrap()
                .lines()
                .any(|s| s == oid));
        }
        let gc = report(&root, &["gc"]);
        assert_eq!(gc["kept"][0]["workspace_id"], w["workspace_id"]);
        assert!(gc["kept"][0]["reason"].as_str().unwrap().contains(oid));
        refused(&root, &["remove", "../wt"], "worktree reflog");
        let preview = git(&repo, &["prune", "--dry-run", "--expire=now"]);
        assert!(!String::from_utf8(preview.stdout).unwrap().contains(oid));

        if only_old_oid {
            // Surviving shared reflogs retain their old commits even when
            // no branch tip reaches them.
            git(&repo, &["branch", "shared-log", oid]);
            git(&repo, &["update-ref", "refs/heads/shared-log", "HEAD"]);
        } else {
            git(&repo, &["tag", "saved", oid]);
        }
        assert_eq!(
            report(&root, &["gc"])["retired"][0]["workspace_id"],
            w["workspace_id"]
        );
        let preview = git(&repo, &["prune", "--dry-run", "--expire=now"]);
        assert!(!String::from_utf8(preview.stdout).unwrap().contains(oid));
    }
}

#[test]
fn a_private_reflogs_old_blob_tree_or_tag_survives_retirement_checks() {
    for kind in ["blob", "tree", "tag"] {
        let root = fixture();
        let repo = root.0.join("repo");
        git(&repo, &["config", "core.hooksPath", "/dev/null"]);
        let w = report(&root, &["add", "--ephemeral", "-b", "feature", "../wt"]);
        let wt = root.0.join("wt");
        fs::write(wt.join("tracked"), b"uncommitted content").unwrap();
        git(&wt, &["add", "tracked"]);
        let object = match kind {
            "blob" => git(&wt, &["rev-parse", ":tracked"]),
            "tree" => git(&wt, &["write-tree"]),
            _ => {
                git(&wt, &["tag", "-a", "-m", "annotation", "temporary"]);
                let object = git(&wt, &["rev-parse", "temporary"]);
                git(&wt, &["tag", "-d", "temporary"]);
                object
            }
        };
        let oid = String::from_utf8(object.stdout).unwrap();
        let oid = oid.trim();
        git(&wt, &["reset", "--hard", "HEAD"]);
        let private = "refs/worktree/snapshot";
        git(&wt, &["update-ref", "--create-reflog", private, oid]);
        git(&wt, &["update-ref", private, "HEAD"]);
        let preview = || {
            let out = git(&repo, &["prune", "--dry-run", "--expire=now"]);
            String::from_utf8(out.stdout).unwrap()
        };
        assert!(!preview().contains(oid));
        refused(&root, &["remove", "../wt"], oid);
        assert_eq!(
            report(&root, &["gc"])["kept"][0]["workspace_id"],
            w["workspace_id"]
        );
        git(&repo, &["update-ref", "refs/tags/saved", oid]);
        assert_eq!(
            report(&root, &["gc"])["retired"][0]["workspace_id"],
            w["workspace_id"]
        );
        assert!(!preview().contains(oid));
    }
}

#[test]
fn private_annotated_tag_needs_its_tag_object_preserved() {
    let root = fixture();
    let repo = root.0.join("repo");
    report(&root, &["add", "-b", "topic", "../wt"]);
    let wt = root.0.join("wt");
    git(&wt, &["tag", "-a", "-m", "preserve annotation", "source"]);
    git(
        &wt,
        &["update-ref", "refs/worktree/archive", "refs/tags/source"],
    );
    git(&wt, &["tag", "-d", "source"]);
    refused(&root, &["remove", "../wt"], "refs/worktree/archive");
    git(
        &wt,
        &["update-ref", "refs/tags/saved", "refs/worktree/archive"],
    );
    report(&root, &["remove", "../wt"]);
    assert_eq!(git(&repo, &["cat-file", "-t", "saved"]).stdout, b"tag\n");
}

#[test]
fn private_retirement_index_does_not_invoke_user_hooks() {
    let root = fixture();
    report(&root, &["add", "-b", "topic", "../wt"]);
    let wt = root.0.join("wt");
    git(&wt, &["update-index", "--assume-unchanged", "tracked"]);
    let hook = root.0.join("hooks/post-index-change");
    fs::write(&hook, b"#!/bin/sh\ncase \"$GIT_INDEX_FILE\" in *cowtree-inspect-*) echo LEAK >> \"$COUNTER\" ;; esac\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let count = root.0.join("count");
    let before = fs::read(&count).unwrap();
    fs::write(wt.join("tracked"), "hidden edit").unwrap();
    refused(&root, &["remove", "../wt"], "tracked or staged changes");
    assert_eq!(fs::read(&count).unwrap(), before);
    fs::write(wt.join("tracked"), "committed").unwrap();
    report(&root, &["remove", "../wt"]);
    assert_eq!(fs::read(count).unwrap(), before);
}

#[test]
fn active_git_operation_blocks_gc_even_with_clean_porcelain() {
    let root = fixture();
    let w = report(
        &root,
        &["add", "--ephemeral", "-b", "merge-target", "../wt"],
    );
    let repo = root.0.join("repo");
    git(&repo, &["commit", "--allow-empty", "-qm", "merge source"]);
    let commit = git(&repo, &["rev-parse", "HEAD"]).stdout;
    let wt = root.0.join("wt");
    git(
        &wt,
        &[
            "merge",
            "--no-ff",
            "--no-commit",
            std::str::from_utf8(&commit).unwrap().trim_end(),
        ],
    );
    assert!(git(&wt, &["status", "--porcelain", "-z"]).stdout.is_empty());
    let merge_head = path_in(&w, "git_admin_dir").join("MERGE_HEAD");
    assert_eq!(fs::read(&merge_head).unwrap(), commit);
    assert_eq!(
        report(&root, &["gc"])["kept"][0]["workspace_id"],
        w["workspace_id"]
    );
    refused(&root, &["remove", "../wt"], "Git operation");
    assert_eq!(fs::read(merge_head).unwrap(), commit);
    git(&wt, &["merge", "--abort"]);
    assert_eq!(
        report(&root, &["gc"])["retired"][0]["workspace_id"],
        w["workspace_id"]
    );
}

#[test]
fn manager_cannot_retire_a_worktree_after_native_git_replaces_its_lock() {
    let root = fixture();
    let w = report(&root, &["add", "--ephemeral", "-b", "feature", "../wt"]);
    let repo = root.0.join("repo");
    git(&repo, &["worktree", "unlock", "../wt"]);
    git(
        &repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "operator inspection",
            "../wt",
        ],
    );
    let lock = path_in(&w, "git_admin_dir").join("locked");
    let original = fs::read(&lock).unwrap();
    refused(&root, &["remove", "../wt"], "lock has changed");
    let gc = report(&root, &["gc"]);
    assert_eq!(gc["kept"][0]["workspace_id"], w["workspace_id"]);
    assert_eq!(fs::read(lock).unwrap(), original);
    assert_eq!(
        git(&root.0.join("wt"), &["branch", "--show-current"]).stdout,
        b"feature\n"
    );
}

#[test]
fn concurrent_launches_restore_a_missing_native_lock_and_respect_foreign_locks() {
    use std::process::Stdio;

    let root = fixture();
    let w = report(&root, &["add", "-b", "feature", "../wt"]);
    let repo = root.0.join("repo");
    let locked = path_in(&w, "git_admin_dir").join("locked");
    let initial = fs::read(&locked).unwrap();
    let mut session = cli(
        &root,
        &[
            "run",
            "../wt",
            "--",
            "sh",
            "-c",
            "touch ../leased; read -r line || :",
        ],
    )
    .stdin(Stdio::piped())
    .spawn()
    .unwrap();
    let gate = session.stdin.take().unwrap();
    wait_for_file(&root.0.join("leased"));
    git(&repo, &["worktree", "unlock", "../wt"]);
    let readers: Vec<_> = (0..4)
        .map(|_| cli(&root, &["run", "../wt", "--", "true"]).spawn().unwrap())
        .collect();
    for mut reader in readers {
        assert!(reader.wait().unwrap().success());
    }
    assert_eq!(fs::read(&locked).unwrap(), initial);

    git(&repo, &["worktree", "unlock", "../wt"]);
    git(
        &repo,
        &["worktree", "lock", "--reason", "operator", "../wt"],
    );
    refused(
        &root,
        &["run", "../wt", "--", "touch", "../unexpected-child"],
        "lock has changed",
    );
    assert!(!root.0.join("unexpected-child").exists());
    assert_eq!(fs::read_to_string(&locked).unwrap().trim_end(), "operator");
    drop(gate);
    assert!(session.wait().unwrap().success());
}

#[test]
fn native_unlock_is_reconciled_without_overwriting_foreign_locks() {
    let root = fixture();
    let w = report(&root, &["add", "-b", "work", "../wt"]);
    let repo = root.0.join("repo");
    let lock = path_in(&w, "git_admin_dir").join("locked");
    let initial = fs::read(&lock).unwrap();
    git(&repo, &["worktree", "unlock", "../wt"]);
    report(&root, &["repair"]);
    assert_eq!(fs::read(&lock).unwrap(), initial);
    git(&repo, &["worktree", "unlock", "../wt"]);
    let shim = root.0.join("shim");
    ok(cli(&root, &["setup", "--shim-dir", shim.to_str().unwrap()])
        .output()
        .unwrap());
    ok(Command::new(shim.join("git"))
        .current_dir(&repo)
        .env("XDG_CONFIG_HOME", root.0.join("config"))
        .env("XDG_STATE_HOME", root.0.join("state"))
        .args(["worktree", "lock", "--reason", "on leave", "../wt"])
        .output()
        .unwrap());
    assert_eq!(fs::read(&lock).unwrap(), initial);
    let attempted = Command::new("git")
        .current_dir(&repo)
        .args(["worktree", "remove", "../wt"])
        .output()
        .unwrap();
    assert!(!attempted.status.success());
    assert!(root.0.join("wt/tracked").exists());
}

#[test]
fn gc_preserves_hidden_index_edits_and_an_active_index_lock() {
    let root = fixture();
    let w = report(&root, &["add", "--ephemeral", "-b", "work", "../wt"]);
    let wt = root.0.join("wt");
    for (set, clear) in [
        ("--assume-unchanged", "--no-assume-unchanged"),
        ("--skip-worktree", "--no-skip-worktree"),
    ] {
        git(&wt, &["update-index", set, "tracked"]);
        fs::write(wt.join("tracked"), b"edited").unwrap();
        assert!(git(&wt, &["status", "--porcelain"]).stdout.is_empty());
        assert_eq!(
            report(&root, &["gc"])["kept"][0]["workspace_id"],
            w["workspace_id"]
        );
        assert_eq!(fs::read(wt.join("tracked")).unwrap(), b"edited");
        git(&wt, &["update-index", clear, "tracked"]);
        git(
            &wt,
            &["-c", "core.hooksPath=/dev/null", "restore", "tracked"],
        );
    }
    git(&wt, &["update-index", "--assume-unchanged", "tracked"]);
    for name in ["index.lock", "next-index-12345.lock"] {
        let lock = path_in(&w, "git_admin_dir").join(name);
        fs::write(&lock, b"git in progress").unwrap();
        assert_eq!(
            report(&root, &["gc"])["kept"][0]["workspace_id"],
            w["workspace_id"]
        );
        assert_eq!(fs::read(&lock).unwrap(), b"git in progress");
        fs::remove_file(lock).unwrap();
    }
    assert_eq!(
        report(&root, &["gc"])["retired"][0]["workspace_id"],
        w["workspace_id"]
    );
}

#[test]
fn amending_in_a_native_git_editor_keeps_its_workspace() {
    let root = fixture();
    let w = report(
        &root,
        &["add", "--ephemeral", "-b", "edit-message", "../wt"],
    );
    let wt = root.0.join("wt");
    let editor = root.0.join("editor");
    fs::write(
        &editor,
        r#"#!/bin/sh
set -eu
touch "$BARRIER/opened"
i=0
while ! test -f "$BARRIER/continue"; do
    test "$i" -lt 500 || exit 2
    i=$((i+1))
    sleep .02
done
echo amended > "$1"
"#,
    )
    .unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
    let mut commit = Command::new("git")
        .current_dir(&wt)
        .env("BARRIER", &root.0)
        .env("GIT_EDITOR", &editor)
        .args(["commit", "-a", "--amend", "-q"])
        .spawn()
        .unwrap();
    for _ in 0..250 {
        if root.0.join("opened").is_file() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(root.0.join("opened").is_file());
    let kept = report(&root, &["gc"]);
    fs::write(root.0.join("continue"), "").unwrap();
    assert!(commit.wait().unwrap().success());
    assert_eq!(kept["kept"][0]["workspace_id"], w["workspace_id"]);
    assert_eq!(git(&wt, &["log", "-1", "--format=%s"]).stdout, b"amended\n");
}

fn assert_retained_git_is_inert(root: &Temp, archived: &Path) {
    let wt = root.0.join("wt");
    let index = git(&wt, &["ls-files", "--stage", "-z"]).stdout;
    for args in [&["status"][..], &["add", "tracked"]] {
        let out = Command::new("git")
            .current_dir(archived)
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?} accepted archived pointer");
    }
    assert_eq!(git(&wt, &["ls-files", "--stage", "-z"]).stdout, index);
}

#[test]
fn retained_files_cannot_rebind_to_a_reused_git_registration() {
    for relative in [false, true] {
        let root = fixture();
        let w = report(&root, &["add", "-b", "first", "../wt"]);
        let wt = root.0.join("wt");
        if relative {
            fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
        }
        fs::write(wt.join("tracked"), "first branch").unwrap();
        git(&wt, &["commit", "-aqm", "first"]);
        let archived = path_in(&report(&root, &["remove", "../wt"]), "retained_files");
        let reused = report(&root, &["add", "-b", "second", "../wt"]);
        assert_eq!(w["git_admin_dir"], reused["git_admin_dir"]);
        assert_retained_git_is_inert(&root, &archived);
        assert_eq!(fs::read(archived.join("tracked")).unwrap(), b"first branch");
    }
}

#[test]
fn repair_and_allocation_guard_legacy_archives_once() {
    for repair in [false, true] {
        let root = fixture();
        report(&root, &["add", "-b", "old", "../wt"]);
        let wt = root.0.join("wt");
        let link = fs::read(wt.join(".git")).unwrap();
        let archived = path_in(&report(&root, &["remove", "../wt"]), "retained_files");
        fs::write(archived.join(".git"), &link).unwrap();
        let unrelated = root
            .0
            .join("repo/.git/cowtree/retained")
            .join(Uuid::new_v4().to_string());
        fs::create_dir(&unrelated).unwrap();
        fs::write(unrelated.join("notes"), "keep").unwrap();
        if repair {
            report(&root, &["repair"]);
        }
        report(&root, &["add", "-b", "next", "../wt"]);
        assert_retained_git_is_inert(&root, &archived);
        assert!(fs::read(archived.join(".git")).unwrap().ends_with(&link));
        assert_eq!(fs::read(unrelated.join("notes")).unwrap(), b"keep");
        report(&root, &["repair"]);
    }
}

#[test]
fn legacy_archive_migration_preserves_a_new_registered_checkout_at_the_archive_path() {
    let root = fixture();
    let repo = root.0.join("repo");
    report(&root, &["add", "-b", "old", "../wt"]);
    let archived = path_in(&report(&root, &["remove", "../wt"]), "retained_files");
    fs::rename(&archived, root.0.join("original-archive")).unwrap();
    git(
        &repo,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "worktree",
            "add",
            "-b",
            "new",
            "../wt",
        ],
    );
    git(
        &repo,
        &["worktree", "move", "../wt", archived.to_str().unwrap()],
    );
    let link = fs::read(archived.join(".git")).unwrap();
    report(&root, &["repair"]);
    assert_eq!(fs::read(archived.join(".git")).unwrap(), link);
    assert_eq!(
        git(&archived, &["branch", "--show-current"]).stdout,
        b"new\n"
    );
}

#[test]
fn late_save_through_open_file_descriptor_reaches_retained_tree() {
    use std::io::Write;
    let root = fixture();
    let w = report(&root, &["add", "-b", "feature", "../wt"]);
    let wt = root.0.join("wt");
    let mut writer = fs::OpenOptions::new()
        .append(true)
        .open(wt.join("tracked"))
        .unwrap();
    let removed = report(&root, &["remove", "../wt"]);
    writer.write_all(b" and saved after removal").unwrap();
    writer.sync_all().unwrap();
    let retained = path_in(&removed, "retained_files");
    let admin = path_in(&removed, "retained_registration");
    assert_eq!(
        fs::read(retained.join("tracked")).unwrap(),
        b"committed and saved after removal"
    );
    assert_eq!(
        fs::read(admin.join("cowtree-id")).unwrap(),
        w["workspace_id"].as_str().unwrap().as_bytes()
    );
    assert!(!wt.exists());
    assert!(
        git(&root.0.join("repo"), &["worktree", "list", "--porcelain"])
            .stdout
            .split(|b| *b == b'\n')
            .all(|line| line != b"branch refs/heads/feature")
    );
    git(
        &root.0.join("repo"),
        &["show-ref", "--verify", "refs/heads/feature"],
    );
}

#[test]
fn repair_never_adopts_a_path_reused_by_an_unmanaged_git_registration() {
    let root = fixture();
    let original = report(&root, &["add", "-b", "previous", "../wt"]);
    let repo = root.0.join("repo");
    git(&repo, &["worktree", "unlock", "../wt"]);
    git(&repo, &["worktree", "remove", "../wt"]);
    // Disable the test hook for this independent native allocation.
    git(
        &repo,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "worktree",
            "add",
            "-b",
            "replacement",
            "../wt",
        ],
    );
    let wt = root.0.join("wt");
    fs::write(wt.join("operator.private"), b"replacement data").unwrap();
    let real_admin = git(&wt, &["rev-parse", "--absolute-git-dir"]).stdout;
    assert!(
        !Path::new(std::str::from_utf8(&real_admin).unwrap().trim_end())
            .join("cowtree-id")
            .exists()
    );
    for args in [
        &["repair"][..],
        &["remove", "../wt"],
        &["run", "../wt", "--", "touch", "unexpected"],
    ] {
        assert!(
            !cli(&root, args).output().unwrap().status.success(),
            "{args:?}"
        );
    }
    assert_eq!(
        report(&root, &["status", "../wt"])[0]["workspace_id"],
        original["workspace_id"]
    );
    assert_eq!(
        git(&wt, &["branch", "--show-current"]).stdout,
        b"replacement\n"
    );
    assert_eq!(
        fs::read(wt.join("operator.private")).unwrap(),
        b"replacement data"
    );
    assert!(!wt.join("unexpected").exists());
}

#[test]
fn launcher_exit_codes_release_its_lease_for_removal() {
    let root = fixture();
    let w = report(&root, &["add", "-b", "feature", "../wt"]);
    fs::write(root.0.join("wt/private-script"), b"#!/bin/sh\nexit 0\n").unwrap();
    for (command, expected) in [
        (vec!["./missing-program"], 127),
        (vec!["./private-script"], 126),
        (vec!["sh", "-c", "kill -TERM $$"], 128 + libc::SIGTERM),
        (
            vec![
                "sh",
                "-c",
                "printf '%s' \"$COWTREE_WORKSPACE_ID\" > ../actual-id; pwd > ../actual-cwd; exit 42",
            ],
            42,
        ),
    ] {
        let out = cli(&root, &["run", "../wt", "--"])
            .args(command)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(expected), "{out:?}");
    }
    assert_eq!(
        fs::read_to_string(root.0.join("actual-id")).unwrap(),
        w["workspace_id"].as_str().unwrap()
    );
    let wt = path_in(&w, "path");
    assert_eq!(
        fs::read_to_string(root.0.join("actual-cwd"))
            .unwrap()
            .trim_end(),
        wt.to_str().unwrap()
    );
    fs::remove_file(wt.join("private-script")).unwrap();
    assert_eq!(
        report(&root, &["remove", "../wt"])["workspace_id"],
        w["workspace_id"]
    );
}

fn wait_for_file(path: &Path) {
    let start = std::time::Instant::now();
    while !path.is_file() {
        assert!(
            start.elapsed().as_secs() < 10,
            "timed out waiting for {path:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn killing_the_launcher_leaves_its_child_lease_live_until_child_exit() {
    use std::io::Read;
    use std::process::Stdio;
    let root = fixture();
    let w = report(&root, &["add", "--ephemeral", "-b", "feature", "../wt"]);
    let mut launcher = cli(
        &root,
        &[
            "run",
            "../wt",
            "--",
            "sh",
            "-c",
            "touch ../running; read -r line; printf 'child done'",
        ],
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();
    // Keep the child's stdin open independently of Child::wait.
    let gate = launcher.stdin.take().unwrap();
    let mut stdout = launcher.stdout.take().unwrap();
    wait_for_file(&root.0.join("running"));
    launcher.kill().unwrap();
    assert_eq!(launcher.wait().unwrap().signal(), Some(libc::SIGKILL));
    refused(&root, &["remove", "../wt"], "CWT_WORKSPACE_BUSY");
    let gc = report(&root, &["gc"]);
    assert_eq!(gc["kept"][0]["workspace_id"], w["workspace_id"]);
    assert!(gc["kept"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("CWT_WORKSPACE_BUSY"));
    drop(gate);
    let mut finished = String::new();
    stdout.read_to_string(&mut finished).unwrap();
    assert_eq!(finished, "child done");
    // EOF tells us all stdout FDs are closed. The kernel may still be
    // releasing other descriptors during this child's exit.
    let start = std::time::Instant::now();
    loop {
        let gc = report(&root, &["gc"]);
        if let Some(retired) = gc["retired"].as_array().unwrap().first() {
            assert_eq!(retired["workspace_id"], w["workspace_id"]);
            break;
        }
        assert!(start.elapsed().as_secs() < 10, "lease outlived child: {gc}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn killed_in_flight_hook_keeps_observable_effects_without_replaying_it() {
    let root = fixture();
    fs::write(
        root.0.join("hooks/post-checkout"),
        br#"#!/bin/sh
set -e
printf 'called\n' >> "$COUNTER"
printf 'hook edit' > tracked
touch ../hook-running
i=0
while test ! -e ../release-hook; do
    i=$((i+1))
    test "$i" -lt 500 || exit 2
    sleep 0.02
done
touch ../hook-finished
"#,
    )
    .unwrap();
    let mut add = cli(&root, &["add", "-b", "feature", "../wt"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_for_file(&root.0.join("hook-running"));
    add.kill().unwrap();
    assert_eq!(add.wait().unwrap().signal(), Some(libc::SIGKILL));
    fs::write(root.0.join("release-hook"), "").unwrap();
    wait_for_file(&root.0.join("hook-finished"));
    for _ in 0..2 {
        refused(&root, &["repair"], "CWT_HOOK_OUTCOME_UNKNOWN");
        assert_eq!(
            report(&root, &["status", "../wt"])[0]["git_readiness"],
            "hook_outcome_unknown"
        );
        assert_eq!(fs::read(root.0.join("count")).unwrap(), b"called\n");
        assert_eq!(fs::read(root.0.join("wt/tracked")).unwrap(), b"hook edit");
    }
    ok(cli(&root, &["eject", "../wt"]).output().unwrap());
    assert_eq!(
        git(
            &root.0.join("wt"),
            &["status", "--porcelain", "--", "tracked"]
        )
        .stdout,
        b" M tracked\n"
    );
}

#[test]
fn interrupted_removal_waits_for_foreign_paths_then_archives_the_original_index() {
    let root = fixture();
    let w = report(&root, &["add", "-b", "feature", "../wt"]);
    let id = w["workspace_id"].as_str().unwrap();
    let wt = path_in(&w, "path");
    let admin = path_in(&w, "git_admin_dir");
    let index = git(&wt, &["ls-files", "--stage", "-z"]).stdout;
    let archived_registration = root
        .0
        .join("repo/.git/cowtree/retained")
        .join(id)
        .join("registration");
    let archived_files = root.0.join(format!(".cowtree-retained-{id}"));

    // Between removal intent and the final Git verification, let a second
    // directory occupy the admin archive. The worktree rename succeeds; the
    // admin rename fails. Both journal files come from the actual CLI.
    let wrappers = root.0.join("wrappers");
    fs::create_dir(&wrappers).unwrap();
    let wrapper = wrappers.join("git");
    fs::write(
        &wrapper,
        br#"#!/bin/sh
set -e
if test "$1" = rev-parse && test "$2" = --absolute-git-dir && test -d "${ARCHIVE%/*}"; then
    mkdir "$ARCHIVE"
    printf 'foreign owner' > "$ARCHIVE/cowtree-id"
fi
PATH=$ORIGINAL_PATH
export PATH
exec git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let original = env::var_os("PATH").unwrap();
    let path =
        env::join_paths(std::iter::once(wrappers).chain(env::split_paths(&original))).unwrap();
    let interrupted = cli(&root, &["remove", "../wt"])
        .env("PATH", path)
        .env("ORIGINAL_PATH", original)
        .env("ARCHIVE", &archived_registration)
        .output()
        .unwrap();
    assert!(!interrupted.status.success(), "{interrupted:?}");
    assert!(!wt.exists(), "{interrupted:?}");
    assert_eq!(
        fs::read(archived_files.join("tracked")).unwrap(),
        b"committed"
    );
    assert_eq!(fs::read(admin.join("cowtree-id")).unwrap(), id.as_bytes());
    assert_eq!(report(&root, &["status"])[0]["lifecycle"], "removing");
    refused(&root, &["repair"], "retained registration owner changed");
    let foreign = root.0.join("foreign-registration");
    fs::rename(&archived_registration, &foreign).unwrap();
    fs::create_dir(&wt).unwrap();
    fs::write(wt.join("new-owner"), b"reused path").unwrap();
    refused(&root, &["repair"], "CWT_RECOVERY_REQUIRED");
    assert_eq!(fs::read(wt.join("new-owner")).unwrap(), b"reused path");
    assert!(admin.join("index").is_file());
    fs::rename(&wt, root.0.join("moved-aside")).unwrap();
    git(
        &admin,
        &["update-ref", "refs/worktree/late", "HEAD:tracked"],
    );
    refused(&root, &["repair"], "refs/worktree/late");
    git(
        &admin,
        &[
            "update-ref",
            "refs/tags/keep-late-object",
            "refs/worktree/late",
        ],
    );
    for _ in 0..2 {
        report(&root, &["repair"]);
        assert!(report(&root, &["status"]).as_array().unwrap().is_empty());
    }
    assert!(!admin.exists());
    assert_eq!(
        fs::read(foreign.join("cowtree-id")).unwrap(),
        b"foreign owner"
    );
    assert_eq!(
        fs::read(archived_registration.join("cowtree-id")).unwrap(),
        id.as_bytes()
    );
    let archived_index = ok(Command::new("git")
        .current_dir(root.0.join("repo"))
        .env("GIT_INDEX_FILE", archived_registration.join("index"))
        .args(["ls-files", "--stage", "-z"])
        .output()
        .unwrap());
    assert_eq!(archived_index.stdout, index);
    report(&root, &["add", "-b", "replacement", "../wt"]);
    assert_retained_git_is_inert(&root, &archived_files);
    git(
        &root.0.join("repo"),
        &["show-ref", "--verify", "refs/heads/feature"],
    );
}

#[test]
fn clean_disabled_repositories_leave_the_user_index_after_the_last_retirement() {
    for disable_first in [true, false] {
        let root = fixture();
        let repo = root.0.join("repo");
        ok(cli(&root, &["enable"]).output().unwrap());
        let id = serde_json::from_slice::<serde_json::Value>(
            &fs::read(repo.join(".git/cowtree/repo.json")).unwrap(),
        )
        .unwrap()["repo_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let index = root.0.join("state/cowtree/repositories").join(id);
        ok(cli(&root, &["add", "--detach", "../wt"]).output().unwrap());
        if disable_first {
            ok(cli(&root, &["disable"]).output().unwrap());
            assert!(index.exists());
        }
        ok(cli(&root, &["remove", "../wt"]).output().unwrap());
        if !disable_first {
            assert!(index.exists());
            ok(cli(&root, &["disable"]).output().unwrap());
        }
        assert!(!index.exists());
        let archived = root.0.join("archived");
        fs::rename(repo, &archived).unwrap();
        fs::create_dir(root.0.join("repo")).unwrap();
        ok(cli(&root, &["repair", "--all"]).output().unwrap());
        ok(cli(&root, &["uninstall"]).output().unwrap());
    }
}

#[test]
fn moving_an_enabled_repository_checks_the_uuid_of_the_old_paths_occupant() {
    for replacement_managed in [false, true] {
        let root = fixture();
        ok(cli(&root, &["enable"]).output().unwrap());
        let repo = root.0.join("repo");
        let moved = root.0.join("moved");
        fs::rename(&repo, &moved).unwrap();
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        if replacement_managed {
            ok(cli(&root, &["enable"]).output().unwrap());
        }
        ok(cli(&root, &["enable"])
            .current_dir(&moved)
            .output()
            .unwrap());
        ok(cli(&root, &["add", "--detach", "../wt"])
            .current_dir(&moved)
            .output()
            .unwrap());
        ok(cli(&root, &["repair", "--all"]).output().unwrap());
        fs::create_dir_all(repo.join(".git/cowtree")).unwrap();
        fs::copy(
            moved.join(".git/cowtree/repo.json"),
            repo.join(".git/cowtree/repo.json"),
        )
        .unwrap();
        refused(&root, &["enable"], "UUID collision");
    }
}

#[test]
fn shim_status_opens_only_the_current_workspaces_records() {
    let root = fixture();
    ok(cli(&root, &["enable"]).output().unwrap());
    let shimdir = root.0.join("shim");
    ok(
        cli(&root, &["setup", "--shim-dir", shimdir.to_str().unwrap()])
            .output()
            .unwrap(),
    );
    ok(cli(&root, &["add", "--detach", "../retired"])
        .output()
        .unwrap());
    let removed = report(&root, &["remove", "../retired"]);
    ok(cli(&root, &["add", "--detach", "../live"])
        .output()
        .unwrap());
    let repo = root.0.join("repo");
    let retired_manifest = repo.join(".git/cowtree/workspaces").join(format!(
        "{}.json",
        removed["workspace_id"].as_str().unwrap()
    ));
    fs::write(retired_manifest, b"intentionally unreadable retired record").unwrap();
    let admin = PathBuf::from(
        String::from_utf8(git(&root.0.join("live"), &["rev-parse", "--absolute-git-dir"]).stdout)
            .unwrap()
            .trim_end(),
    );
    for (i, cwd) in [repo, root.0.join("live"), admin].into_iter().enumerate() {
        let trace = root.0.join(format!("trace-{i}"));
        ok(Command::new(shimdir.join("git"))
            .args(["rev-parse", "--verify", "HEAD"])
            .current_dir(cwd)
            .env("GIT_TRACE2_EVENT", &trace)
            .env("XDG_CONFIG_HOME", root.0.join("config"))
            .env("XDG_STATE_HOME", root.0.join("state"))
            .output()
            .unwrap());
        let starts = fs::read_to_string(trace)
            .unwrap()
            .lines()
            .filter(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["event"] == "start"
            })
            .count();
        assert_eq!(starts, 2, "one discovery plus the original Git command");
    }
    assert!(!cli(&root, &["repair"]).output().unwrap().status.success());
}

#[test]
fn plain_enable_uses_git_readiness_with_a_previous_personal_grant() {
    let root = fixture();
    let marker = root.0.join("repo/.git/cowtree/enabled");
    ok(cli(&root, &["enable"]).output().unwrap());
    fs::write(marker.with_file_name("bun-policy.json"), b"{}").unwrap();
    // Before the marker encoded the selected preset a local grant implied environment.
    fs::write(&marker, b"1\n").unwrap();
    ok(cli(&root, &["disable"]).output().unwrap());
    ok(cli(&root, &["enable"]).output().unwrap());
    let added = report(&root, &["add", "--detach", "../plain"]);
    assert_eq!(added["environment_requested"], false);
    assert!(marker.with_file_name("bun-policy.json").is_file());
}

#[test]
fn delayed_readiness_cannot_prepare_a_replacement_at_the_same_path() {
    let root = fixture();
    let old: WorkspaceHandle =
        serde_json::from_value(report(&root, &["add", "-b", "old", "../reuse"])).unwrap();
    ok(cli(&root, &["remove", "../reuse"]).output().unwrap());
    let current = report(&root, &["add", "-b", "new", "../reuse"]);
    let c = GitContext::discover(&root.0.join("repo")).unwrap();
    let error = engine::ensure_allocation_ready(&c, &old, ReadyLevel::Environment).unwrap_err();
    assert!(
        error.to_string().contains("changed since agent allocation"),
        "{error:#}"
    );
    assert_eq!(report(&root, &["status", "../reuse"])[0], current);
}

#[test]
fn repository_discovery_preserves_newlines_in_git_directory_paths() {
    let root = fixture();
    let moved = root.0.join("repo\nwith newline");
    fs::rename(root.0.join("repo"), &moved).unwrap();
    let c = GitContext::discover(&moved).unwrap();
    assert_eq!(c.common_dir, moved.join(".git").canonicalize().unwrap());
}
