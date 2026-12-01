//! Operations on private builders and completed dependency trees. Never follow
//! a package symlink when copying or hashing a directory.
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::{symlink, PermissionsExt},
    path::{Component, Path, PathBuf},
};

pub(super) fn relative(path: &Path) -> Result<&Path> {
    ensure!(
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|c| matches!(c, Component::Normal(s) if s != ".git")),
        "invalid dependency path {}",
        path.display()
    );
    Ok(path)
}

pub(super) fn real_parents(root: &Path, rel: &Path) -> Result<()> {
    let mut prefix = root.to_owned();
    for part in relative(rel)?.parent().unwrap().components() {
        prefix.push(part);
        ensure!(
            prefix.symlink_metadata()?.is_dir(),
            "dependency path traverses a symlink at {}",
            prefix.display()
        );
    }
    Ok(())
}

fn entries(path: &Path) -> io::Result<Vec<OsString>> {
    let mut names = fs::read_dir(path)?
        .map(|e| Ok(e?.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

pub(super) fn field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn hash_entry(path: &Path, relative: &Path, hash: &mut Sha256, stat: bool) -> Result<()> {
    let meta = path.symlink_metadata()?;
    field(hash, relative.as_os_str().as_encoded_bytes());
    field(hash, &meta.permissions().mode().to_le_bytes());
    if stat {
        for field_value in [
            meta.dev(),
            meta.ino(),
            meta.ctime() as u64,
            meta.ctime_nsec() as u64,
            meta.len(),
        ] {
            field(hash, &field_value.to_le_bytes());
        }
        if !meta.is_dir() {
            return Ok(());
        }
    }
    if meta.is_dir() {
        for name in entries(path)? {
            hash_entry(&path.join(&name), &relative.join(name), hash, stat)?;
        }
    } else if meta.is_file() {
        field(hash, &meta.len().to_le_bytes());
        let mut reader = File::open(path)?;
        let mut data = [0; 65536];
        loop {
            let n = reader.read(&mut data)?;
            if n == 0 {
                break;
            }
            hash.update(&data[..n]);
        }
    } else if meta.file_type().is_char_device() && meta.rdev() == 0 {
        field(hash, b"overlay-whiteout");
    } else {
        ensure!(
            meta.is_symlink(),
            "unsupported special file {}",
            path.display()
        );
        field(hash, fs::read_link(path)?.as_os_str().as_encoded_bytes());
    }
    Ok(())
}

pub(super) fn digest(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    hash_entry(path, Path::new(""), &mut hash, false)?;
    Ok(crate::journal::hex(&hash.finalize()))
}

pub(super) fn signature(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    hash_entry(path, Path::new(""), &mut hash, true)?;
    Ok(crate::journal::hex(&hash.finalize()))
}

fn validate_links(root: &Path, path: &Path) -> Result<()> {
    let meta = path.symlink_metadata()?;
    if meta.is_symlink() {
        let link = fs::read_link(path)?;
        ensure!(
            link.is_relative(),
            "absolute dependency link {}",
            path.display()
        );
        // Require both the lexical traversal and every successfully resolved
        // link chain to stay inside the builder. Reject dangling links.
        let mut cursor = path.parent().unwrap().to_owned();
        for part in link.components() {
            match part {
                Component::Normal(name) => {
                    ensure!(name != ".git", "dependency link points into Git metadata");
                    cursor.push(name);
                }
                Component::ParentDir => {
                    ensure!(cursor != root, "dependency link escapes builder");
                    cursor.pop();
                }
                Component::CurDir => (),
                _ => anyhow::bail!("invalid dependency link"),
            }
        }
        let target = path.canonicalize().context("unresolved dependency link")?;
        ensure!(
            target.starts_with(root),
            "dependency link resolves outside builder at {}",
            path.display()
        );
    } else if meta.is_dir() {
        for name in entries(path)? {
            ensure!(name != ".git", ".git in dependency payload");
            validate_links(root, &path.join(name))?;
        }
    }
    Ok(())
}

pub(super) fn copy_checked(root: &Path, dest: &Path, rel: &Path, flush: bool) -> Result<()> {
    validate_links(&root.canonicalize()?, &root.join(rel))?;
    fs::create_dir_all(dest.join(rel).parent().unwrap())?;
    copy_tree(&root.join(rel), &dest.join(rel), flush)
}

pub(super) fn copy_tree(source: &Path, destination: &Path, flush: bool) -> Result<()> {
    let meta = source.symlink_metadata()?;
    if meta.is_dir() {
        fs::create_dir(destination)?;
        for name in entries(source)? {
            copy_tree(&source.join(&name), &destination.join(name), flush)?;
        }
        fs::set_permissions(destination, meta.permissions())?;
    } else if meta.is_file() {
        // Rust uses copy_file_range where supported (and never hardlinks).
        fs::copy(source, destination)?;
        if flush {
            File::open(destination)?.sync_all()?;
        }
    } else {
        ensure!(
            meta.is_symlink(),
            "unsupported dependency file {}",
            source.display()
        );
        symlink(fs::read_link(source)?, destination)?;
    }
    Ok(())
}

pub(super) fn sync_directories(path: &Path) -> Result<()> {
    for name in entries(path)? {
        let child: PathBuf = path.join(name);
        if child.symlink_metadata()?.is_dir() {
            sync_directories(&child)?;
        }
    }
    File::open(path)?.sync_all()?;
    Ok(())
}

// Check packages whose lifecycle would otherwise have executed. esbuild and
// Rollup ship selected platform binaries; exercise those through their real
// Node interface. Other native builds and arbitrary scripts stay private.
pub(super) fn portable(builder: &Path, input: &super::Inputs, approved_lock: bool) -> Result<bool> {
    use std::collections::BTreeSet;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(&input.bun);
    let out = cmd
        .current_dir(builder)
        .args(["pm", "default-trusted"])
        .output()?;
    ensure!(
        out.status.success(),
        "cannot inspect Bun trusted dependency defaults"
    );
    let trusted = String::from_utf8(out.stdout)?
        .lines()
        .filter_map(|s| s.trim().strip_prefix("- ").map(str::to_owned))
        .collect::<BTreeSet<_>>();
    let mut checks = Vec::new();
    let mut pending = input
        .modules
        .iter()
        .map(|rel| builder.join(rel))
        .filter(|p| p.exists())
        .collect::<Vec<_>>();
    while let Some(dir) = pending.pop() {
        for name in entries(&dir)? {
            let path = dir.join(&name);
            let meta = path.symlink_metadata()?;
            if meta.is_dir() {
                pending.push(path);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            if name == "package.json"
                && dir.parent().is_some_and(|p| {
                    p.ends_with("node_modules")
                        || p.parent().is_some_and(|p| p.ends_with("node_modules"))
                })
            {
                let v: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
                let pkg = v["name"].as_str().unwrap_or("");
                if trusted.contains(pkg)
                    && ["preinstall", "install", "postinstall"]
                        .iter()
                        .any(|k| v["scripts"].get(k).is_some())
                {
                    if pkg == "esbuild" {
                        checks.push((
                            dir.clone(),
                            "require(process.argv[1]).transformSync('let x=1')",
                        ));
                    } else {
                        eprintln!("cowtree: trusted install script requires destination ({pkg})");
                        return Ok(false);
                    }
                }
            }
            if path.extension().is_some_and(|ext| ext == "node") {
                if path.components().any(|part| part.as_os_str() == "@rollup") {
                    // Bun may retain both musl and glibc optional packages on
                    // Linux. Exercise the native binding selected by Rollup.
                    let owner = dir
                        .ancestors()
                        .find(|p| p.ends_with("node_modules"))
                        .context("missing Rollup module root")?;
                    checks.push((owner.join("rollup"), "require(require('node:path').join(process.argv[1],'dist/parseAst.js')).parseAst('let x=1')"));
                } else {
                    eprintln!(
                        "cowtree: unverified native module {}",
                        path.strip_prefix(builder)?.display()
                    );
                    return Ok(false);
                }
            }
            if name == "binding.gyp" {
                eprintln!(
                    "cowtree: native build input {}",
                    path.strip_prefix(builder)?.display()
                );
                return Ok(false);
            }
        }
    }
    if !checks.is_empty() {
        if !approved_lock {
            return Ok(false);
        }
        let Ok(node) = super::inputs::exe("node") else {
            return Ok(false);
        };
        checks.sort_unstable();
        checks.dedup();
        for (path, script) in checks {
            let result = Command::new(&node)
                .env_clear()
                .current_dir(builder)
                .arg("-e")
                .arg(script)
                .arg(&path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            if !result.success() {
                eprintln!(
                    "cowtree: dependency executable probe failed for {}",
                    path.strip_prefix(builder)?.display()
                );
                return Ok(false);
            }
        }
    }
    Ok(true)
}
