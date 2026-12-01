//! A small generated history is the input. Two independent repositories run
//! the same commands, with native Git providing the expected result.
use super::{ok, Fixture};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

// SplitMix64 gives each reported seed its own reproducible sequence.
struct Case(u64);

impl Case {
    fn draw(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    }
}

fn generated_history(f: &Fixture, seed: u64) {
    let mut case = Case(seed);
    let prefixes: &[&[u8]] = &[
        b"-dash",
        b"with space",
        b"line\nbreak",
        b"octet-\xff",
        "한글".as_bytes(),
    ];
    // The first generated version contains text, binary, empty and executable
    // files. The second also changes a file's type and removes a tracked path.
    fs::write(
        f.repo.join(".gitattributes"),
        b"*.txt text eol=crlf\n*.bin -text\n",
    )
    .unwrap();
    for i in 0..(6 + case.draw() % 9) {
        let dir = f.repo.join(format!("group-{}", case.draw() % 4));
        fs::create_dir_all(&dir).unwrap();
        let mut name = prefixes[case.draw() as usize % prefixes.len()].to_vec();
        let ext = if i % 2 == 0 { "txt" } else { "bin" };
        name.extend(format!("-{i}.{ext}").bytes());
        let path = dir.join(OsString::from_vec(name));
        let bytes = match i % 4 {
            0 => Vec::new(),
            1 => (0..1 + case.draw() % 128)
                .map(|_| case.draw() as u8)
                .collect(),
            _ => format!("{}\n{}\n", case.draw(), case.draw()).into_bytes(),
        };
        fs::write(&path, bytes).unwrap();
        if case.draw() & 1 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    f.git(["add", "-A"]);
    f.git(["commit", "-qm", "generated tree"]);
    fs::remove_file(f.repo.join("run-me")).unwrap();
    symlink("tracked", f.repo.join("run-me")).unwrap();
    fs::remove_file(f.repo.join("relative-link")).unwrap();
    fs::write(f.repo.join("tracked"), format!("revision {seed}\n")).unwrap();
    f.git(["add", "-A"]);
    f.git(["commit", "-qm", "type change and deletion"]);
}

fn checkout_states_match(f: &Fixture, native: &Path, managed: &Path) {
    for args in [
        &["rev-parse", "HEAD"][..],
        &["symbolic-ref", "--quiet", "HEAD"],
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads/",
        ],
        &["ls-files", "--stage", "-z"],
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    ] {
        let observe = |path: &Path| {
            f.cmd(&f.original)
                .current_dir(path)
                .args(args)
                .output()
                .unwrap()
        };
        let a = observe(native);
        let b = observe(managed);
        if args[0] == "symbolic-ref" {
            assert!(a.status.success() || a.status.code() == Some(1));
        } else {
            assert!(a.status.success(), "{args:?}: {:?}", a.stderr);
        }
        assert_eq!(
            (a.status.code(), a.stdout),
            (b.status.code(), b.stdout),
            "{args:?}"
        );
    }
    let paths = ok(f
        .cmd(&f.original)
        .current_dir(native)
        .args(["ls-files", "-z"]))
    .stdout;
    for raw in paths.split(|&ch| ch == 0).filter(|p| !p.is_empty()) {
        let path = OsStr::from_bytes(raw);
        let a = native.join(path);
        let b = managed.join(path);
        let ma = fs::symlink_metadata(&a).unwrap();
        let mb = fs::symlink_metadata(&b).unwrap();
        assert_eq!(
            ma.permissions().mode(),
            mb.permissions().mode(),
            "{path:?} in {native:?} vs {managed:?}"
        );
        if ma.is_symlink() {
            assert_eq!(
                fs::read_link(a).unwrap(),
                fs::read_link(b).unwrap(),
                "{path:?} in {native:?} vs {managed:?}"
            );
        } else {
            assert_eq!(
                fs::read(a).unwrap(),
                fs::read(b).unwrap(),
                "{path:?} in {native:?} vs {managed:?}"
            );
        }
    }
}

fn compare_case(seed: u64, backend: Option<&str>) {
    let f = Fixture::new();
    if let Some(backend) = backend {
        assert!(matches!(backend, "git-checkout" | "overlay" | "cow-clone"));
        fs::write(
            f.repo.join(".cowtree.toml"),
            format!("version=1\n[workspace]\nbackend='{backend}'\n"),
        )
        .unwrap();
    }
    generated_history(&f, seed);
    let control = f.root.join("native/repo");
    fs::create_dir(control.parent().unwrap()).unwrap();
    ok(f.cmd(&f.original)
        .args(["clone", "-q", "--no-hardlinks", "."])
        .arg(&control));
    f.configure();
    for repo in [&f.repo, &control] {
        let config = |key: &str, value: &str| {
            ok(f.cmd(&f.original)
                .current_dir(repo)
                .args(["config", key, value]));
        };
        config(
            "core.autocrlf",
            ["false", "true", "input"][(seed % 3) as usize],
        );
        config("index.version", if seed & 1 == 0 { "2" } else { "4" });
        ok(f.cmd(&f.original)
            .current_dir(repo)
            .args(["branch", "topic", "HEAD^"]));
        // A dirty source index and worktree must both remain private.
        fs::write(repo.join("tracked"), b"staged only\n").unwrap();
        ok(f.cmd(&f.original)
            .current_dir(repo)
            .args(["add", "--", "tracked"]));
        fs::write(repo.join("tracked"), b"working copy only\n").unwrap();
        fs::write(repo.join("personal"), b"untracked\n").unwrap();
    }
    let source_state = |repo: &Path| {
        let observe = |args: &[&str]| ok(f.cmd(&f.original).current_dir(repo).args(args)).stdout;
        (
            observe(&["diff", "--cached", "--binary"]),
            observe(&["diff", "--binary"]),
            observe(&["status", "--porcelain=v1", "-z"]),
            fs::read(repo.join("personal")).unwrap(),
        )
    };
    let original = source_state(&f.repo);
    assert_eq!(source_state(&control), original);
    let reference = if (seed / 4) & 1 == 0 { "HEAD" } else { "HEAD^" };
    let args: &[&str] = match seed % 4 {
        0 => &[
            "worktree",
            "add",
            "--detach",
            "--",
            "../checkout",
            reference,
        ],
        1 => &[
            "worktree",
            "add",
            "-b",
            "feature/new",
            "../checkout",
            reference,
        ],
        2 => &["worktree", "add", "--", "../checkout", "topic"],
        _ => &["worktree", "add", "../checkout"],
    };
    ok(f.cmd(&f.original).current_dir(&control).args(args));
    ok(f.shim().args(args));
    let native = control.parent().unwrap().join("checkout");
    let managed = f.root.join("checkout");
    // Ensure this input exercised a managed allocation, even on a host whose
    // only available materialization backend is Git checkout.
    let status = ok(f
        .cmd(env!("CARGO_BIN_EXE_cowtree"))
        .args(["status", "--json"])
        .arg(&managed));
    let workspaces: Vec<serde_json::Value> = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0]["git_readiness"], "ready");
    if let Some(expected) = backend {
        assert_eq!(workspaces[0]["backend"], expected);
    }
    checkout_states_match(&f, &native, &managed);
    assert!(!managed.join("personal").exists());
    assert_eq!(source_state(&f.repo), original);
    assert_eq!(source_state(&control), original);
    ok(f.shim().args(["worktree", "remove", "../checkout"]));
    ok(f.cmd(&f.original)
        .current_dir(&control)
        .args(["worktree", "remove", "../checkout"]));
    assert!(!managed.exists() && !native.exists());
    assert_eq!(source_state(&f.repo), original);
    assert_eq!(source_state(&control), original);
}

#[test]
fn generated_checkout_matches_native_git() {
    fn setting(name: &str, default: u64) -> u64 {
        match std::env::var(name) {
            Ok(value) => value
                .parse()
                .unwrap_or_else(|_| panic!("{name} requires a decimal u64")),
            Err(std::env::VarError::NotPresent) => default,
            Err(err) => panic!("{name}: {err}"),
        }
    }
    let first = setting("COWTREE_GIT_FUZZ_SEED", 0);
    let cases = setting("COWTREE_GIT_FUZZ_CASES", 8);
    let backend = std::env::var("COWTREE_GIT_FUZZ_BACKEND").ok();
    assert!(
        (1..=1024).contains(&cases),
        "COWTREE_GIT_FUZZ_CASES must be 1..=1024"
    );
    for offset in 0..cases {
        let seed = first.wrapping_add(offset);
        eprintln!("replay: COWTREE_GIT_FUZZ_SEED={seed} COWTREE_GIT_FUZZ_CASES=1");
        compare_case(seed, backend.as_deref());
    }
}
