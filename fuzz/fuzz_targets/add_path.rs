#![no_main]

use libfuzzer_sys::fuzz_target;
use simgit_cli::git_compat::add_path;
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};

fuzz_target!(|input: &[u8]| {
    // NUL separates process arguments and cannot occur inside a Unix argv element.
    let mut args: Vec<_> = input
        .split(|&b| b == 0)
        .map(|bytes| OsString::from_vec(bytes.to_vec()))
        .collect();

    // Arbitrary option mixtures, including malformed or unsupported options.
    if let Some(path) = add_path(&args) {
        assert!(!path.as_os_str().is_empty());
        assert!(args.iter().any(|arg| arg == path.as_os_str()));
    }
    args.insert(0, "--orphan".into());
    assert!(add_path(&args).is_none());

    // Construct a supported invocation and predict its destination from the
    // generated operands, independent of the parser's option scan.
    let mut fields = input.split(|&b| b == 0);
    let selector = fields.next().unwrap_or_default();
    let flags = selector.first().copied().unwrap_or(0);
    let path = fields.next().unwrap_or(selector);
    let branch = fields.next().unwrap_or(b"feature");
    let reference = fields.next().unwrap_or(b"HEAD");

    args.clear();
    match flags & 3 {
        1 => args.extend(["-b".into(), OsString::from_vec(branch.to_vec())]),
        2 => args.push("--detach".into()),
        3 => args.push("-d".into()),
        _ => {}
    }
    // Options may also appear after an ordinary (unquoted) destination.
    if flags & 8 != 0 && !path.starts_with(b"-") {
        args.insert(0, OsString::from_vec(path.to_vec()));
        args.push("--".into());
    } else {
        args.push("--".into());
        args.push(OsString::from_vec(path.to_vec()));
    }
    if flags & 4 != 0 {
        args.push(OsString::from_vec(reference.to_vec()));
    }
    let parsed = add_path(&args);
    let expected = (!path.is_empty()).then_some(path);
    assert_eq!(
        parsed.as_deref().map(|p| p.as_os_str().as_bytes()),
        expected
    );

    // Once past "--", adding a third positional argument must delegate to Git.
    if flags & 4 == 0 {
        args.push("HEAD".into());
    }
    args.push("extra".into());
    assert!(add_path(&args).is_none());
});
