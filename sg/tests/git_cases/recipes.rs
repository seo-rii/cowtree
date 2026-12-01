//! Checkout recipes whose observable worktree differs from a plain blob copy.
use super::{ok, Fixture};
use std::fs;
use std::path::{Path, PathBuf};

fn checkouts(f: &Fixture, name: &str) -> (PathBuf, PathBuf) {
    let native = f.root.join(format!("native-{name}"));
    let managed = f.root.join(format!("managed-{name}"));
    for (mut git, path) in [(f.cmd(&f.original), &native), (f.shim(), &managed)] {
        ok(git
            .args(["worktree", "add", "--detach"])
            .arg(path)
            .arg("HEAD"));
    }
    let status = ok(f
        .cmd(env!("CARGO_BIN_EXE_cowtree"))
        .args(["status", "--json"])
        .arg(&managed));
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status[0]["git_readiness"], "ready");
    (native, managed)
}

fn compare_git(f: &Fixture, a: &Path, b: &Path, args: &[&str]) -> Vec<u8> {
    let read = |wt: &Path| ok(f.cmd(&f.original).current_dir(wt).args(args)).stdout;
    let native = read(a);
    assert_eq!(native, read(b), "{args:?}");
    native
}

#[test]
fn cone_checkout_preserves_sparse_index_and_excluded_directories() {
    let f = Fixture::new();
    for file in ["src/app/main", "src/lib/module", "docs/nested/guide"] {
        let path = f.repo.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, file).unwrap();
    }
    f.git(["add", "."]);
    f.git(["commit", "-qm", "sparse tree"]);
    f.git([
        "sparse-checkout",
        "set",
        "--cone",
        "--sparse-index",
        "src/app",
    ]);
    f.configure();
    let (native, managed) = checkouts(&f, "sparse");
    let sparse = compare_git(
        &f,
        &native,
        &managed,
        &["ls-files", "--sparse", "--stage", "-z"],
    );
    assert!(sparse
        .split(|&b| b == 0)
        .any(|entry| entry.starts_with(b"040000 ") && entry.ends_with(b"\tdocs/")));
    assert_eq!(
        compare_git(&f, &native, &managed, &["sparse-checkout", "list"]),
        b"src/app\n"
    );
    assert!(compare_git(&f, &native, &managed, &["status", "--porcelain=v1", "-z"]).is_empty());
    for wt in [native, managed] {
        assert_eq!(fs::read(wt.join("src/app/main")).unwrap(), b"src/app/main");
        assert!(!wt.join("src/lib").exists());
        assert!(!wt.join("docs").exists());
    }
}

#[test]
fn filter_redefinition_at_same_commit_changes_new_checkouts() {
    let f = Fixture::new();
    fs::write(f.repo.join(".gitattributes"), "payload filter=recipe\n").unwrap();
    fs::write(f.repo.join("payload"), "stored:hello\n").unwrap();
    f.git(["add", "."]);
    f.git(["commit", "-qm", "filtered payload"]);
    let oid = f.git(["rev-parse", "HEAD"]).stdout;
    f.git(["config", "filter.recipe.required", "true"]);
    f.configure();
    for variant in ["first", "second"] {
        f.git([
            "config",
            "filter.recipe.clean",
            &format!("sed 's/^{variant}:/stored:/'"),
        ]);
        f.git([
            "config",
            "filter.recipe.smudge",
            &format!("sed 's/^stored:/{variant}:/'"),
        ]);
        let (native, managed) = checkouts(&f, variant);
        assert_eq!(
            compare_git(&f, &native, &managed, &["rev-parse", "HEAD"]),
            oid
        );
        let expected = format!("{variant}:hello\n");
        for wt in [&native, &managed] {
            assert_eq!(fs::read(wt.join("payload")).unwrap(), expected.as_bytes());
        }
        compare_git(&f, &native, &managed, &["ls-files", "--stage", "-z"]);
        assert!(compare_git(&f, &native, &managed, &["status", "--porcelain=v1", "-z"]).is_empty());
    }
    assert_eq!(
        fs::read(f.root.join("managed-first/payload")).unwrap(),
        b"first:hello\n"
    );
}

#[test]
fn uninitialized_submodule_keeps_gitlink_oid_and_empty_directory() {
    let f = Fixture::new();
    let module = f.root.join("module");
    ok(f.cmd(&f.original)
        .args(["clone", "-q", "--no-hardlinks", "."])
        .arg(&module));
    f.git([
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "-q",
        "../module",
        "deps/child",
    ]);
    f.git(["commit", "-qm", "superproject with gitlink"]);
    f.git(["submodule", "deinit", "--", "deps/child"]);
    f.configure();
    let (native, managed) = checkouts(&f, "submodule");
    let index = compare_git(
        &f,
        &native,
        &managed,
        &["ls-files", "--stage", "--", "deps/child"],
    );
    let child_oid = ok(f
        .cmd(&f.original)
        .current_dir(&module)
        .args(["rev-parse", "HEAD"]))
    .stdout;
    let expected = format!(
        "160000 {} 0\tdeps/child\n",
        std::str::from_utf8(&child_oid).unwrap().trim_end()
    );
    assert_eq!(index, expected.as_bytes());
    let status = compare_git(
        &f,
        &native,
        &managed,
        &["submodule", "status", "--", "deps/child"],
    );
    assert!(status.starts_with(b"-"));
    assert!(compare_git(&f, &native, &managed, &["status", "--porcelain=v1", "-z"]).is_empty());
    for wt in [&native, &managed] {
        assert!(fs::read_dir(wt.join("deps/child"))
            .unwrap()
            .next()
            .is_none());
    }
    ok(f.shim().args(["worktree", "remove"]).arg(&managed));
}
