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
            level: ReadyLevel::Git,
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
    assert_eq!(path.as_bytes(), ok(event(create)).stdout);
    let path = path.trim_end();
    let mut remove = serde_json::json!({"hook_event_name":"WorktreeRemove","session_id":"s2","cwd":cwd,"worktree_path":path});
    assert!(!event(remove.clone()).status.success());
    assert!(Path::new(path).join("tracked").is_file());
    remove["session_id"] = "s1".into();
    ok(event(remove.clone()));
    ok(event(remove));
    assert!(!Path::new(path).exists());
}
