use crate::{git, isolated, success, Fixture};
use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::process::{Command, Output};

fn cowtree(f: &Fixture) -> Command {
    let mut cmd = isolated(env!("CARGO_BIN_EXE_cowtree"));
    cmd.current_dir(&f.repo)
        .env("HOME", &f.root)
        .env("XDG_STATE_HOME", f.root.join("state"))
        .env("SIMGIT_POPULATE", "checkout");
    cmd
}

fn json(out: Output) -> Value {
    success(&out);
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn managed_provider_preserves_its_string_path_contract_before_creating_refs() {
    let f = Fixture::new();
    success(&cowtree(&f).arg("enable").output().unwrap());
    let raw = f.root.join(OsStr::from_bytes(b"wt-\xff"));
    let alias = f.root.join("alias");
    fs::create_dir(&raw).unwrap();
    symlink(&raw, &alias).unwrap();
    let target = alias.join("linked");
    let resolved = raw.join("linked");
    let refused = f
        .command()
        .args(["--json", "add", "topic", "--path"])
        .arg(&target)
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("UTF-8"));
    assert!(!target.exists());
    assert!(!crate::branch_exists(&f.repo, "topic"));

    let add = f
        .command()
        .args(["add", "topic", "--path"])
        .arg(&target)
        .output()
        .unwrap();
    success(&add);
    let mut printed = resolved.as_os_str().as_bytes().to_vec();
    printed.push(b'\n');
    assert_eq!(add.stdout, printed);
    let manifest = json(
        cowtree(&f)
            .args(["--json", "status"])
            .arg(&target)
            .output()
            .unwrap(),
    );
    assert_eq!(
        manifest[0]["path"],
        serde_json::json!(resolved.as_os_str().as_bytes())
    );
    let token = format!(
        "cowtree:{}:{}",
        manifest[0]["workspace_id"].as_str().unwrap(),
        manifest[0]["generation"].as_u64().unwrap()
    );
    let refused = f
        .command()
        .args(["--json", "remove", &token])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(target.join(".git").is_file());
    let removed = f.command().args(["remove", &token]).output().unwrap();
    success(&removed);
    assert_eq!(removed.stdout, printed);
}

#[test]
fn missing_registration_is_observed_before_repair_releases_the_path() {
    let f = Fixture::new();
    let create = || {
        json(
            cowtree(&f)
                .args(["--json", "add", "--detach", "../topic", "HEAD"])
                .output()
                .unwrap(),
        )
    };
    let w = create();
    let status = || {
        json(
            cowtree(&f)
                .args(["--json", "status", "../topic"])
                .output()
                .unwrap(),
        )[0]
        .clone()
    };
    git(&f.repo, &["worktree", "unlock", "../topic"]);
    git(&f.repo, &["worktree", "remove", "../topic"]);
    assert_eq!(status()["lifecycle"], "registration_missing");
    assert_eq!(status()["git_readiness"], "unavailable");
    assert_eq!(status()["workspace_id"], w["workspace_id"]);
    let report = json(cowtree(&f).args(["--json", "repair"]).output().unwrap());
    assert_eq!(report[0]["state"], "externally_removed");
    let manifest = f
        .repo
        .join(".git/cowtree/workspaces")
        .join(format!("{}.json", w["workspace_id"].as_str().unwrap()));
    assert!(manifest.is_file());
    assert_ne!(create()["workspace_id"], w["workspace_id"]);
}

#[test]
fn repair_keeps_partial_or_replaced_registrations_and_their_files() {
    let f = Fixture::new();
    success(
        &cowtree(&f)
            .args(["add", "--detach", "../topic", "HEAD"])
            .output()
            .unwrap(),
    );
    let path = f.root.join("topic");
    let parked = f.root.join("parked");
    fs::rename(&path, &parked).unwrap();
    let observe = || {
        json(
            cowtree(&f)
                .args(["--json", "status", "../topic"])
                .output()
                .unwrap(),
        )[0]
        .clone()
    };
    assert_eq!(observe()["lifecycle"], "registration_missing");
    assert!(!cowtree(&f).arg("repair").output().unwrap().status.success());
    fs::write(&path, "parked elsewhere").unwrap();
    assert_eq!(observe()["lifecycle"], "registration_changed");
    assert!(!cowtree(&f).arg("repair").output().unwrap().status.success());
    assert_eq!(fs::read_to_string(&path).unwrap(), "parked elsewhere");
    fs::remove_file(&path).unwrap();
    fs::rename(&parked, &path).unwrap();
    assert_eq!(observe()["git_readiness"], "ready");

    git(&f.repo, &["worktree", "unlock", "../topic"]);
    git(&f.repo, &["worktree", "remove", "../topic"]);
    git(
        &f.repo,
        &["worktree", "add", "--detach", "../topic", "HEAD"],
    );
    fs::write(path.join("local-data"), b"replacement").unwrap();
    assert_eq!(observe()["lifecycle"], "registration_changed");
    assert!(!cowtree(&f).arg("repair").output().unwrap().status.success());
    assert_eq!(fs::read(path.join("local-data")).unwrap(), b"replacement");
    git(&path, &["rev-parse", "--verify", "HEAD"]);
}

#[test]
fn an_inaccessible_workspace_parent_does_not_hide_other_workspaces() {
    let f = Fixture::new();
    fs::create_dir(f.root.join("tasks")).unwrap();
    for path in ["../tasks/old", "../live"] {
        success(
            &cowtree(&f)
                .args(["add", "--detach", path, "HEAD"])
                .output()
                .unwrap(),
        );
    }
    fs::rename(f.root.join("tasks"), f.root.join("parked")).unwrap();
    fs::write(f.root.join("tasks"), "moved").unwrap();
    let report = json(cowtree(&f).args(["--json", "status"]).output().unwrap());
    let records = report.as_array().unwrap();
    assert_eq!(records.len(), 2);
    let state = |p: &str| {
        let path = f.root.join(p);
        records
            .iter()
            .find(|w| w["path"].as_str() == path.to_str())
            .unwrap()
    };
    assert_eq!(state("live")["lifecycle"], "ready");
    assert_eq!(state("tasks/old")["lifecycle"], "registration_unavailable");
    assert!(!cowtree(&f).arg("repair").output().unwrap().status.success());
    assert_eq!(fs::read(f.root.join("tasks")).unwrap(), b"moved");
}

#[test]
fn provider_discovers_repositories_with_literal_path_bytes() {
    for name in [
        b"repo-\xff".as_slice(),
        b"first\nsecond\n",
        b" leading and trailing ",
    ] {
        let f = Fixture::new();
        let repo = f.root.join(OsStr::from_bytes(name));
        fs::rename(&f.repo, &repo).unwrap();
        let cwd = repo.join("nested");
        fs::create_dir(&cwd).unwrap();
        success(
            &cowtree(&f)
                .current_dir(&cwd)
                .arg("enable")
                .output()
                .unwrap(),
        );
        let target = f.root.join("target");
        let allocation = json(
            f.command()
                .current_dir(&cwd)
                .args(["--json", "add", "topic", "--path"])
                .arg(&target)
                .output()
                .unwrap(),
        );
        assert_eq!(allocation["path"].as_str(), target.to_str());
        assert!(crate::branch_exists(&repo, "topic"));
        let state = json(
            cowtree(&f)
                .current_dir(&cwd)
                .args(["--json", "status"])
                .arg(&target)
                .output()
                .unwrap(),
        );
        let token = format!(
            "cowtree:{}:{}",
            state[0]["workspace_id"].as_str().unwrap(),
            state[0]["generation"].as_u64().unwrap()
        );
        success(
            &f.command()
                .current_dir(&cwd)
                .args(["--json", "remove", &token])
                .output()
                .unwrap(),
        );
        assert!(!target.exists());
    }
}
