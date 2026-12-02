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
