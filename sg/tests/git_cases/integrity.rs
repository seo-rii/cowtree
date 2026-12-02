use super::*;
use std::time::{Duration, Instant};

#[test]
fn checkout_hook_uses_the_target_cwd_and_git_command_configuration() {
    let f = Fixture::new();
    f.configure();
    let sub = f.repo.join("sub");
    fs::create_dir(&sub).unwrap();
    let other = f.root.join("other");
    f.git([OsStr::new("init"), OsStr::new("-q"), other.as_os_str()]);
    fs::create_dir_all(f.repo.join(".git/hooks")).unwrap();
    let hook = f.repo.join(".git/hooks/post-checkout");
    fs::write(
        &hook,
        b"#!/bin/sh\nset -eu\ntest \"$(git config --bool test.flag)\" = true\ntest \"$(git config --bool test.empty)\" = false\ntest \"$GIT_PREFIX\" = sub/\ntest -z \"${GIT_DIR+x}\"\ntest -z \"${GIT_WORK_TREE+x}\"\ngit -C \"$OTHER\" config --local test.checkout \"$(git config pair.a=b.value)\"\nprintf '%s\\n' \"$2\" >> seen\n",
    ).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    for (i, mut git) in [f.cmd(&f.original), f.shim()].into_iter().enumerate() {
        let target = f.root.join(format!("target-{i}"));
        let value = format!("checkout '{i}' ! ");
        ok(git
            .current_dir(&sub)
            .env("OTHER", &other)
            .env("PROFILE", &value)
            .args([
                "-c",
                "test.unrelated=true",
                "--config-env=pair.a=b.value=PROFILE",
                "-c",
                "test.flag",
                "-c",
                "test.empty=",
                "worktree",
                "add",
                "--detach",
            ])
            .arg(&target)
            .arg("HEAD"));
        assert_eq!(
            fs::read(target.join("seen")).unwrap(),
            f.git(["rev-parse", "HEAD"]).stdout
        );
        assert_eq!(
            ok(f.cmd(&f.original)
                .current_dir(&other)
                .args(["config", "--local", "test.checkout"]))
            .stdout,
            format!("{value}\n").as_bytes()
        );
        assert_eq!(
            f.cmd(&f.original)
                .args(["config", "--local", "test.checkout"])
                .status()
                .unwrap()
                .code(),
            Some(1)
        );
        let orig = ok(f.cmd(&f.original).current_dir(&target).args([
            "rev-parse",
            "--verify",
            "ORIG_HEAD",
        ]));
        assert_eq!(orig.stdout, f.git(["rev-parse", "HEAD"]).stdout);
    }
}

#[test]
fn explicit_managed_path_must_match_the_requested_branch() {
    let f = Fixture::new();
    f.configure();
    for branch in ["alpha", "beta"] {
        ok(f.shim()
            .args(["worktree", "add", "-b", branch])
            .arg(f.root.join(branch)));
    }
    let invoke = |branch: &str| {
        f.cmd(env!("CARGO_BIN_EXE_simgit"))
            .args([
                "run",
                branch,
                "--path",
                "../beta",
                "--",
                "git",
                "branch",
                "--show-current",
            ])
            .output()
            .unwrap()
    };
    assert!(!invoke("alpha").status.success());
    let child = invoke("beta");
    assert!(child.status.success(), "{child:?}");
    assert_eq!(child.stdout, b"beta\n");
}

#[test]
fn managed_run_forwards_sigint_sent_to_its_pid() {
    let f = Fixture::new();
    f.configure();
    ok(f.shim().args(["worktree", "add", "--detach", "../work"]));
    let marker = f.root.join("work/started");
    let mut run = f.cmd(env!("CARGO_BIN_EXE_cowtree")).args([
        "run", "../work","--", "sh", "-c",
        "trap 'exit 43' INT; touch started; i=0; while [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done; exit 3",
    ]).spawn().unwrap();
    let start = Instant::now();
    while !marker.exists() {
        assert!(start.elapsed() < Duration::from_secs(10) && run.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: the child PID belongs to the unreaped launcher.
    assert_eq!(unsafe { libc::kill(run.id() as i32, libc::SIGINT) }, 0);
    assert_eq!(run.wait().unwrap().code(), Some(43));
}

#[test]
fn post_checkout_matches_native_for_configured_hooks_and_shebangless_files() {
    let f = Fixture::new();
    f.configure();
    fs::create_dir_all(f.repo.join(".git/hooks")).unwrap();
    let file = f.repo.join(".git/hooks/post-checkout");
    fs::write(&file, b"printf 'file\\n' >> hook-order\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    let program = f.root.join("configured");
    fs::write(&program, b"#!/bin/sh\nset -eu\ntest -z \"${GIT_DIR+x}\"\nprintf '%s:%s:%s\\n' \"$1\" \"$2\" \"$4\" >> hook-order\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    for name in ["first", "disabled", "last"] {
        f.git(["config", &format!("hook.{name}.event"), "post-checkout"]);
        f.git([
            "config",
            &format!("hook.{name}.command"),
            &format!("'{}' {name}", program.display()),
        ]);
    }
    f.git(["config", "hook.disabled.enabled", "false"]);
    // A simple configured program can share a name with a shell builtin.
    let commands = f.root.join("hook-bin");
    fs::create_dir(&commands).unwrap();
    let executable = commands.join("true");
    fs::write(
        &executable,
        b"#!/bin/sh\nprintf 'external:%s\\n' \"$3\" >> hook-order\n",
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    f.git(["config", "hook.executable.event", "post-checkout"]);
    f.git(["config", "hook.executable.command", "true"]);
    let path = std::env::join_paths(
        std::iter::once(commands).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    for (num, git) in [&f.original, &f.root.join("bin/git")].iter().enumerate() {
        ok(f.cmd(git)
            .env("PATH", &path)
            .args(["worktree", "add", "--detach"])
            .arg(f.root.join(format!("hooks{num}"))));
    }
    let native = fs::read(f.root.join("hooks0/hook-order")).unwrap();
    let managed = fs::read(f.root.join("hooks1/hook-order")).unwrap();
    assert_eq!(managed, native);
    assert!(native.ends_with(b"file\n"));
    let supports = f
        .cmd(&f.original)
        .args(["hook", "list", "post-checkout"])
        .output()
        .unwrap()
        .status
        .success();
    if supports {
        assert_eq!(
            String::from_utf8(native)
                .unwrap()
                .lines()
                .map(|l| l.split(':').next().unwrap())
                .collect::<Vec<_>>(),
            ["first", "last", "external", "file"]
        );
    }
}

#[test]
fn interrupt_before_hook_in_subdirectory() {
    use simgit_cli::engine::{
        self, CreateRequest, EventSink, GitContext, ReadyLevel, WorkspaceHandle,
    };
    let Some(target) = std::env::var_os("COWTREE_TEST_INTERRUPTED_HOOK_TARGET") else {
        return;
    };
    struct Stop;
    impl EventSink for Stop {
        fn transition(&self, w: &WorkspaceHandle) {
            if w.lifecycle == "git_ready" {
                std::process::exit(71);
            }
        }
    }
    let ctx = GitContext::discover(&std::env::current_dir().unwrap()).unwrap();
    let plan = engine::plan_create(
        &ctx,
        CreateRequest {
            path: PathBuf::from(&target),
            args: vec!["--detach".into(), target, "HEAD".into()],
            level: ReadyLevel::Git,
        },
    )
    .unwrap();
    engine::apply_create(plan, &Stop).unwrap();
    panic!("creation never reached git_ready");
}

#[test]
fn replay_uses_the_original_hook_context_and_preserves_a_foreign_checkout() {
    let f = Fixture::new();
    f.configure();
    let origin = f.repo.join("original-subdirectory");
    let target = f.root.join("dest");
    fs::create_dir(&origin).unwrap();
    f.git(["config", "core.hooksPath", "local-hooks"]);
    let hooks = f.repo.join("local-hooks");
    fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    fs::write(
        &hook,
        b"#!/bin/sh\nprintf '%s\\n' \"$GIT_PREFIX\" >> replayed\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let interrupted = f
        .cmd(std::env::current_exe().unwrap())
        .current_dir(&origin)
        .arg("--exact")
        .arg("integrity::interrupt_before_hook_in_subdirectory")
        .env("COWTREE_TEST_INTERRUPTED_HOOK_TARGET", &target)
        .env_remove("GIT_CONFIG_NOSYSTEM")
        .env("SIMGIT_POPULATE", "checkout")
        .output()
        .unwrap();
    assert_eq!(interrupted.status.code(), Some(71), "{interrupted:?}");
    let parked = f.repo.join("parked");
    fs::rename(&origin, &parked).unwrap();
    f.git([OsStr::new("init"), OsStr::new("-q"), origin.as_os_str()]);
    let repair = || {
        f.cmd(env!("CARGO_BIN_EXE_cowtree"))
            .arg("repair")
            .output()
            .unwrap()
    };
    let refused = repair();
    assert!(!refused.status.success(), "{refused:?}");
    assert!(String::from_utf8_lossy(&refused.stderr).contains("original checkout for the hook"));
    assert!(!target.join("replayed").exists());
    fs::rename(&origin, f.root.join("foreign")).unwrap();
    fs::rename(&parked, &origin).unwrap();
    let out = repair();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        fs::read(target.join("replayed")).unwrap(),
        b"original-subdirectory/\n"
    );
}

#[test]
fn hook_discovery_respects_the_callers_execute_permission() {
    let f = Fixture::new();
    f.configure();
    let hooks = f.repo.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let file = hooks.join("post-checkout");
    fs::write(&file, b"#!/bin/sh\ntouch hook-ran\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o601)).unwrap();
    for (num, git) in [&f.original, &f.root.join("bin/git")].iter().enumerate() {
        ok(f.cmd(git)
            .args(["worktree", "add", "--detach"])
            .arg(f.root.join(format!("mode{num}"))));
    }
    assert_eq!(
        f.root.join("mode0/hook-ran").exists(),
        f.root.join("mode1/hook-ran").exists()
    );
}

#[test]
fn lifecycle_operands_use_gits_raw_suffix_before_filesystem_resolution() {
    let f = Fixture::new();
    f.configure();
    for path in ["../one", "../two", "../a/duplicate", "../b/duplicate"] {
        ok(f.shim().args(["worktree", "add", "--detach", path]));
    }
    symlink("../one", f.repo.join("two")).unwrap();
    symlink("../b/duplicate", f.repo.join("duplicate")).unwrap();
    let status = |path: &str| {
        let list = ok(f
            .cmd(env!("CARGO_BIN_EXE_cowtree"))
            .args(["--json", "status", path]));
        serde_json::from_slice::<serde_json::Value>(&list.stdout).unwrap()[0].clone()
    };
    for (operand, target) in [
        ("two", "../two"),
        ("./two", "../one"),
        ("two/", "../one"),
        ("duplicate", "../b/duplicate"),
        ("a/duplicate", "../a/duplicate"),
    ] {
        let native = f
            .cmd(&f.original)
            .args(["worktree", "lock", operand])
            .output()
            .unwrap();
        let state = status(target);
        assert!(String::from_utf8_lossy(&native.stderr)
            .contains(state["workspace_id"].as_str().unwrap()));
        ok(f.shim()
            .args(["worktree", "lock", "--reason", operand, operand]));
        assert_eq!(status(target)["user_lock_reason"], operand);
        ok(f.shim().args(["worktree", "unlock", operand]));
    }
    for arg in ["one/", "a//duplicate", "a/./duplicate", "missing/../one"] {
        let native = f
            .cmd(&f.original)
            .args(["worktree", "lock", arg])
            .output()
            .unwrap();
        let shim = f.shim().args(["worktree", "lock", arg]).output().unwrap();
        assert!(!native.status.success());
        assert_eq!(
            (shim.status.code(), shim.stderr),
            (native.status.code(), native.stderr)
        );
    }
    f.git(["config", "core.ignoreCase", "true"]);
    for op in ["TWO", "../a/DUPLICATE"] {
        ok(f.shim()
            .args(["worktree", "lock", "--reason", "folded", op]));
    }
    assert_eq!(status("../two")["user_lock_reason"], "folded");
    assert_eq!(status("../a/duplicate")["user_lock_reason"], "folded");

    // A unique unmanaged suffix wins even when the local spelling resolves
    // to a managed path.
    f.git(["worktree", "add", "--detach", "../unmanaged"]);
    symlink("../one", f.repo.join("unmanaged")).unwrap();
    ok(f.shim()
        .args(["worktree", "lock", "--reason", "native", "unmanaged"]));
    assert!(status("../one")["user_lock_reason"].is_null());
    assert_eq!(
        fs::read(f.repo.join(".git/worktrees/unmanaged/locked")).unwrap(),
        b"native\n"
    );
}

#[test]
fn configured_index_change_hooks_observe_only_the_real_destination_index() {
    let f = Fixture::new();
    f.configure();
    let hook = f.root.join("observe-index");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf '%s\\n' \"$1|$2|${GIT_INDEX_FILE-}\" >> .generated-index\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    f.git(["config", "hook.project-index.event", "post-index-change"]);
    f.git([
        OsStr::new("config"),
        OsStr::new("hook.project-index.command"),
        hook.as_os_str(),
    ]);
    f.git(["worktree", "add", "--detach", "../native", "HEAD"]);
    ok(f.shim()
        .args(["worktree", "add", "--detach", "../managed", "HEAD"]));
    let native = fs::read(f.root.join("native/.generated-index")).ok();
    let managed = fs::read(f.root.join("managed/.generated-index")).ok();
    assert_eq!(managed, native);
    if let Some(bytes) = native {
        assert_eq!(bytes, b"1|0|\n");
    }
}

#[test]
fn a_relative_hook_directory_can_supply_an_index_hook_only_in_the_target_commit() {
    let f = Fixture::new();
    f.configure();
    let hooks = f.repo.join(".project-hooks");
    fs::create_dir(&hooks).unwrap();
    let file = hooks.join("post-index-change");
    fs::write(
        &file,
        "#!/bin/sh\nprintf '%s\\n' \"$1 $2\" >> .generated-index\n",
    )
    .unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    f.git(["add", ".project-hooks"]);
    f.git(["commit", "-qm", "hook"]);
    f.git(["branch", "with-hook"]);
    f.git(["reset", "--hard", "HEAD^"]);
    f.git(["config", "core.hooksPath", ".project-hooks"]);
    f.git(["worktree", "add", "--detach", "../native", "with-hook"]);
    ok(f.shim()
        .args(["worktree", "add", "--detach", "../managed", "with-hook"]));
    for target in ["native", "managed"] {
        assert_eq!(
            fs::read(f.root.join(target).join(".generated-index")).unwrap(),
            b"1 0\n"
        );
    }
}

#[test]
fn creation_on_an_unborn_head_matches_the_installed_gits_inference() {
    let f = Fixture::new();
    f.configure();
    for (case, options) in [
        ("infer", vec![]),
        ("new", vec!["-b", "feature"]),
        ("detached", vec!["--detach"]),
    ] {
        let mut results = Vec::new();
        for (kind, git) in [
            ("native", &f.original),
            ("managed", &f.root.join("bin/git")),
        ] {
            let base = f.root.join(kind).join(case);
            let repo = base.join("repo");
            fs::create_dir_all(&repo).unwrap();
            ok(f.cmd(&f.original)
                .current_dir(&repo)
                .args(["init", "-q", "-b", "main"]));
            ok(f.cmd(env!("CARGO_BIN_EXE_cowtree"))
                .current_dir(&repo)
                .arg("enable"));
            let out = f
                .cmd(git)
                .current_dir(&repo)
                .args(["worktree", "add"])
                .args(&options)
                .arg("../topic")
                .output()
                .unwrap();
            let state = if out.status.success() {
                let target = base.join("topic");
                let head = ok(f
                    .cmd(&f.original)
                    .current_dir(&target)
                    .args(["symbolic-ref", "HEAD"]));
                assert!(!f
                    .cmd(&f.original)
                    .current_dir(&target)
                    .args(["rev-parse", "--verify", "HEAD"])
                    .output()
                    .unwrap()
                    .status
                    .success());
                Some(head.stdout)
            } else {
                assert!(!base.join("topic").exists());
                None
            };
            assert!(!repo.join(".git/cowtree/workspaces").exists());
            results.push((out.status.code(), state, out.stderr));
        }
        assert_eq!(results[0], results[1], "{case}");
    }

    // An explicit existing base is fully manageable even if the invoking
    // checkout itself has just switched to an unborn branch.
    f.git(["checkout", "--orphan", "unborn"]);
    ok(f.shim()
        .args(["worktree", "add", "--detach", "../existing", "main"]));
    ok(f.cmd(env!("CARGO_BIN_EXE_cowtree"))
        .args(["status", "../existing"]));
}

#[test]
fn a_disabled_hook_directory_allows_native_and_managed_registration() {
    let f = Fixture::new();
    f.configure();
    let sub = f.repo.join("launch");
    fs::create_dir(&sub).unwrap();
    f.git(["config", "core.hooksPath", "/dev/null"]);
    let file = f.repo.join(".git/hooks/post-checkout");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"#!/bin/sh\nexit 51\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    for (n, mut git) in [f.cmd(&f.original), f.shim()].into_iter().enumerate() {
        let path = f.root.join(format!("disabled-{n}"));
        ok(git
            .current_dir(&sub)
            .args(["worktree", "add", "--detach"])
            .arg(&path));
        assert_eq!(fs::read(path.join("tracked")).unwrap(), b"first\n");
    }
}

#[test]
fn checkout_hook_can_source_the_selected_gits_shell_helpers() {
    let f = Fixture::new();
    f.configure();
    let repo_hooks = f.repo.join(".git/hooks");
    fs::create_dir_all(&repo_hooks).unwrap();
    let hook = repo_hooks.join("post-checkout");
    fs::write(&hook, b"#!/bin/sh\n. cowtree-test-helper\nprintf '%s\\n' \"$helper_value\" \"$GIT_EXEC_PATH\" \"$PATH\" > helpers\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let helper_dir = f.root.join("git helpers");
    fs::create_dir(&helper_dir).unwrap();
    fs::write(
        helper_dir.join("cowtree-test-helper"),
        b"helper_value=loaded\n",
    )
    .unwrap();
    for (index, exec_path) in [helper_dir.as_os_str(), OsStr::new("../git helpers")]
        .iter()
        .enumerate()
    {
        let outputs: Vec<_> = [&f.original, &f.root.join("bin/git")]
            .iter()
            .enumerate()
            .map(|(n, git)| {
                let path = f.root.join(format!("with-helpers-{index}-{n}"));
                ok(f.cmd(git)
                    .env("GIT_EXEC_PATH", exec_path)
                    .args(["worktree", "add", "--detach"])
                    .arg(&path));
                fs::read(path.join("helpers")).unwrap()
            })
            .collect();
        assert_eq!(outputs[0], outputs[1]);
        assert!(outputs[0].starts_with(b"loaded\n"));
    }
}

#[test]
fn required_environment_backend_is_checked_before_override_and_bare_registration() {
    let f = Fixture::new();
    f.configure();
    let bare = f.root.join("bare");
    ok(f.cmd(&f.original)
        .args(["clone", "-q", "--bare", "."])
        .arg(&bare));
    ok(f.cmd(env!("CARGO_BIN_EXE_cowtree"))
        .current_dir(&bare)
        .arg("enable"));
    for (index, backend) in ["OVERLAY", "CoW", "REFLINK"].iter().enumerate() {
        for (cwd, globals) in [
            (&f.repo, &["-c", "core.autocrlf=false"][..]),
            (&bare, &[][..]),
        ] {
            let target = f.root.join(format!("required-{index}"));
            let output = f
                .shim()
                .current_dir(cwd)
                .env("SIMGIT_POPULATE", backend)
                .args(globals)
                .args(["worktree", "add", "--detach"])
                .arg(&target)
                .output()
                .unwrap();
            assert!(!output.status.success() && !target.exists());
            assert!(String::from_utf8_lossy(&output.stderr).contains("CWT_CAPABILITY_UNAVAILABLE"));
        }
    }
    let result = f
        .shim()
        .env("SIMGIT_POPULATE", "CHECKOUT")
        .args([
            "-c",
            "core.autocrlf=false",
            "worktree",
            "add",
            "--detach",
            "../checkout",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
}
