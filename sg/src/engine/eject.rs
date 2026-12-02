//! Convert a managed workspace while retaining the original layers. The
//! staging directory lives on the destination volume so one exchange installs
//! the verified candidate without exposing a missing workspace path.
use super::*;

fn archive_dir(w: &WorkspaceHandle) -> Result<PathBuf> {
    let parent = w.path.parent().context("workspace has no parent")?;
    Ok(parent.join(format!(
        ".cowtree-eject-{}-{}",
        w.workspace_id, w.operation_id
    )))
}

fn owner_lock(w: &WorkspaceHandle) -> Result<Option<String>> {
    ensure!(
        w.user_lock_reason.is_none(),
        "clear the user lock before ejecting"
    );
    match fs::read_to_string(w.git_admin_dir.join("locked")) {
        Ok(value) => {
            ensure!(value.trim_end() == reason(w), "manager lock was replaced");
            Ok(Some(value))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn eject(c: &GitContext, p: &Path) -> Result<WorkspaceHandle> {
    let _guard = exclusive(c, &normalized(c, p)?)?;
    let mut w = require(c, p)?;
    if !w.lifecycle.starts_with("eject_") {
        let unmaterialized = w.lifecycle == "backend_unavailable";
        if unmaterialized {
            verify_unmaterialized(c, &w)?;
        } else {
            health(c, &w)?;
        }
        ensure!(
            owner_lock(&w)?.is_some(),
            "expected manager lock before ejecting"
        );
        w.operation_id = Uuid::new_v4().to_string();
        let phase = if w.backend == "overlay" && !unmaterialized {
            "eject_copying"
        } else {
            "eject_unlocking"
        };
        stage(c, &mut w, phase, &())?;
    }
    resume(c, &mut w)?;
    Ok(w)
}

pub(super) fn resume(c: &GitContext, w: &mut WorkspaceHandle) -> Result<()> {
    let result = (|| -> Result<()> {
        ensure!(
            w.git_admin_dir.parent() == Some(c.common_dir.join("worktrees").as_path())
                && fs::read(w.git_admin_dir.join("cowtree-id"))? == w.workspace_id.as_bytes(),
            "registered workspace identity changed"
        );
        let locked = owner_lock(w)?.is_some();
        ensure!(
            locked || w.lifecycle == "eject_unlocking",
            "expected manager lock during eject"
        );
        if w.backend == "overlay" && w.lifecycle != "eject_unlocking" {
            #[cfg(target_os = "linux")]
            linux::convert(c, w, true)?;
            #[cfg(not(target_os = "linux"))]
            bail!("overlay conversion requires Linux");
        }
        ensure!(
            w.lifecycle == "eject_unlocking",
            "unrecognized eject phase {}",
            w.lifecycle
        );
        verify_registration(c, w)?;
        if owner_lock(w)?.is_some() {
            success(
                c.command()
                    .args(["worktree", "unlock", "--"])
                    .arg(&w.path)
                    .status()?,
            )?;
        }
        File::open(&w.git_admin_dir)?.sync_all()?;
        w.manager_lock = false;
        w.backend = "git-checkout".into();
        stage(c, w, "ejected", &())?;
        Ok(())
    })();
    result.with_context(|| {
        format!(
            "CWT_RECOVERY_REQUIRED: eject at {:?}, retained workspace staging {}",
            w.path,
            archive_dir(w).map_or_else(|_| "(unavailable)".into(), |p| format!("{p:?}"))
        )
    })
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};

    #[derive(Serialize, Deserialize, PartialEq)]
    struct Originals {
        upper: String,
        index: String,
    }

    #[derive(Serialize, Deserialize)]
    struct Verified {
        workspace_id: String,
        operation_id: String,
        #[serde(with = "journal::path")]
        upper: PathBuf,
        originals: Originals,
        view: String,
        candidate: (u64, u64),
        marker_hash: String,
        boot: String,
        namespace: String,
    }

    fn hash(bytes: &[u8]) -> String {
        journal::hex(&Sha256::digest(bytes))
    }

    fn field(h: &mut Sha256, bytes: &[u8]) {
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    }

    // Use the link itself, including for dangling symlinks. An inaccessible
    // xattr or a change mid-read makes the conversion retryable.
    fn attributes(path: &Path, h: &mut Sha256) -> Result<()> {
        let name = CString::new(path.as_os_str().as_bytes())?;
        // Most files have no attributes. The kernel can report this without a buffer.
        // SAFETY: the third argument is zero and the path is NUL-terminated.
        let n = unsafe { libc::llistxattr(name.as_ptr(), std::ptr::null_mut(), 0) };
        if n < 0 {
            let e = Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENOTSUP) {
                field(h, &[]);
                return Ok(());
            }
            return Err(e.into());
        }
        if n == 0 {
            field(h, &[]);
            return Ok(());
        }
        let mut names = vec![0u8; n as usize];
        // SAFETY: the length matches the writable buffer.
        let read =
            unsafe { libc::llistxattr(name.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
        if read < 0 {
            return Err(Error::last_os_error())
                .with_context(|| format!("list xattrs at {:?}", path));
        }
        names.truncate(usize::try_from(read)?);
        let mut keys = names
            .split(|b| *b == 0)
            .filter(|k| !k.is_empty())
            .collect::<Vec<_>>();
        keys.sort_unstable();
        for key in keys {
            field(h, key);
            let key = CString::new(key)?;
            let mut value = vec![0u8; 65536];
            // SAFETY: both C strings and the entire destination are valid.
            let n = unsafe {
                libc::lgetxattr(
                    name.as_ptr(),
                    key.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            if n < 0 {
                return Err(Error::last_os_error().into());
            }
            field(h, &value[..n as usize]);
        }
        field(h, &[]);
        Ok(())
    }

    fn stat_id(p: &Path) -> Result<(u64, u64)> {
        let m = p.symlink_metadata()?;
        ensure!(m.is_dir(), "not a directory: {:?}", p);
        Ok((m.dev(), m.ino()))
    }

    fn unescape(bytes: &[u8]) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                let digits = bytes
                    .get(i + 1..i + 4)
                    .context("truncated mountinfo escape")?;
                ensure!(
                    digits.iter().all(|v| matches!(v, b'0'..=b'7')),
                    "invalid mountinfo escape"
                );
                output.push(u8::from_str_radix(std::str::from_utf8(digits)?, 8)?);
                i += 4;
            } else {
                output.push(bytes[i]);
                i += 1;
            }
        }
        Ok(output)
    }

    fn mounted(root: &Path) -> Result<bool> {
        let mut found = false;
        for row in fs::read("/proc/self/mountinfo")?
            .split(|b| *b == b'\n')
            .filter(|s| !s.is_empty())
        {
            let field = row
                .split(|b| *b == b' ')
                .nth(4)
                .context("invalid mountinfo")?;
            let decoded = unescape(field)?;
            let dir = Path::new(OsStr::from_bytes(&decoded));
            if dir == root {
                found = true
            } else {
                ensure!(
                    !dir.starts_with(root),
                    "nested mount at {:?}; unmount before ejecting",
                    dir
                )
            }
        }
        Ok(found)
    }

    struct Inspection {
        meta: Sha256,
        links: HashMap<(u64, u64), PathBuf>,
        bytes: u64,
        dev: u64,
        upper: bool,
        flush: bool,
    }

    impl Inspection {
        fn visit(&mut self, root: &Path, relative: &Path) -> Result<()> {
            let p = if relative.as_os_str().is_empty() {
                root.to_owned()
            } else {
                root.join(relative)
            };
            let m = p.symlink_metadata()?;
            ensure!(m.dev() == self.dev, "nested filesystem changed at {:?}", p);
            field(&mut self.meta, relative.as_os_str().as_bytes());
            for v in [
                u64::from(m.mode()),
                u64::from(m.uid()),
                u64::from(m.gid()),
                m.mtime() as u64,
                m.mtime_nsec() as u64,
            ] {
                field(&mut self.meta, &v.to_le_bytes());
            }
            if self.upper {
                // Detect a write/replacement even when bytes return to their previous value.
                for v in [m.ino(), m.ctime() as u64, m.ctime_nsec() as u64] {
                    field(&mut self.meta, &v.to_le_bytes())
                }
            }
            attributes(&p, &mut self.meta)?;
            if m.is_dir() {
                let mut names = fs::read_dir(&p)?
                    .map(|v| v.map(|e| e.file_name()))
                    .collect::<std::io::Result<Vec<_>>>()?;
                names.sort();
                for name in names {
                    self.visit(root, &relative.join(name))?;
                }
                if self.flush {
                    File::open(p)?.sync_all()?;
                }
            } else if m.is_file() {
                if m.nlink() > 1 {
                    let first = self
                        .links
                        .entry((m.dev(), m.ino()))
                        .or_insert_with(|| relative.to_owned());
                    field(&mut self.meta, first.as_os_str().as_bytes());
                } else {
                    field(&mut self.meta, relative.as_os_str().as_bytes());
                }
                self.bytes = self.bytes.saturating_add(m.blocks().saturating_mul(512));
                if self.flush {
                    File::open(p)?.sync_all()?;
                }
            } else {
                ensure!(
                    m.is_symlink()
                        || (self.upper && m.file_type().is_char_device() && m.rdev() == 0),
                    "unsupported special file at {:?}",
                    p
                );
            }
            Ok(())
        }
    }

    fn inspect(root: &Path, upper: bool, flush: bool) -> Result<(String, u64)> {
        mounted(root)?; // rejects bind mounts inside the tree as well as nested filesystems
        let mut state = Inspection {
            meta: Sha256::new(),
            links: HashMap::new(),
            bytes: 0,
            dev: stat_id(root)?.0,
            upper,
            flush,
        };
        state.visit(root, Path::new(""))?;
        let content = environment::tree_digest(root)?;
        field(&mut state.meta, content.as_bytes());
        Ok((journal::hex(&state.meta.finalize()), state.bytes))
    }

    fn originals(w: &WorkspaceHandle, upper: &Path) -> Result<Originals> {
        ensure!(
            !w.git_admin_dir.join("index.lock").try_exists()?,
            "CWT_WORKSPACE_BUSY Git index update in progress"
        );
        Ok(Originals {
            upper: inspect(upper, true, false)?.0,
            index: hash(&fs::read(w.git_admin_dir.join("index"))?),
        })
    }

    fn space(parent: &Path, needed: u64) -> Result<()> {
        let p = CString::new(parent.as_os_str().as_bytes())?;
        let mut info = std::mem::MaybeUninit::uninit();
        // SAFETY: libc initializes the entire struct on success.
        if unsafe { libc::statvfs(p.as_ptr(), info.as_mut_ptr()) } != 0 {
            return Err(Error::last_os_error().into());
        }
        let info = unsafe { info.assume_init() };
        ensure!(
            u128::from(info.f_bavail) * u128::from(info.f_frsize) >= u128::from(needed),
            "insufficient space for a private checkout (requires approximately {needed} bytes)"
        );
        Ok(())
    }

    fn preflight(c: &GitContext, w: &WorkspaceHandle) -> Result<PathBuf> {
        worktree::repair_registered(&c.common_dir, &w.path)?;
        verify_registration(c, w)?;
        ensure!(
            mounted(&w.path)?,
            "expected a mounted workspace at {:?}",
            w.path
        );
        worktree::registered_upper(&c.common_dir, &w.path)
    }

    fn copy(c: &GitContext, w: &mut WorkspaceHandle) -> Result<()> {
        let upper = preflight(c, w)?;
        let mut arena = archive_dir(w)?;
        if arena.try_exists()? {
            // A partial private copy can contain useful evidence. Build a new
            // one under a new durable operation rather than deleting or updating it.
            w.operation_id = Uuid::new_v4().to_string();
            stage(c, w, "eject_copying", &())?;
            arena = archive_dir(w)?;
        }
        let before = originals(w, &upper)?;
        let (view, bytes) = inspect(&w.path, false, false)?;
        let parent = w.path.parent().context("missing workspace parent")?;
        space(parent, bytes)?;
        fs::DirBuilder::new().mode(0o700).create(&arena)?;
        File::open(parent)?.sync_all()?;
        let checkout = arena.join("checkout");
        fs::create_dir(&checkout)?;
        success(
            Command::new("cp")
                .args(["-a", "--one-file-system", "--reflink=auto", "--"])
                .arg(w.path.join("."))
                .arg(&checkout)
                .status()?,
        )?;
        let copied_view = inspect(&checkout, false, true)?.0;
        ensure!(
            inspect(&w.path, false, false)?.0 == view,
            "CWT_WORKSPACE_BUSY workspace contents changed during eject copy; stop writers and retry cowtree eject"
        );
        let after = originals(w, &upper)?;
        ensure!(
            after.upper == before.upper,
            "CWT_WORKSPACE_BUSY overlay upper changed during eject copy; stop writers and retry cowtree eject"
        );
        ensure!(
            after.index == before.index,
            "CWT_WORKSPACE_BUSY Git index changed during eject copy; finish Git operations and retry cowtree eject"
        );
        ensure!(
            copied_view == view,
            "eject staging copy differs from the verified workspace at {:?}; inspect the retained copy at {:?}",
            w.path, checkout
        );
        let record = Verified {
            workspace_id: w.workspace_id.clone(),
            operation_id: w.operation_id.clone(),
            upper,
            originals: before,
            view,
            candidate: stat_id(&checkout)?,
            marker_hash: hash(&fs::read(w.git_admin_dir.join("simgit-overlay"))?),
            boot: fs::read_to_string("/proc/sys/kernel/random/boot_id")?,
            namespace: fs::read_link("/proc/self/ns/mnt")?.display().to_string(),
        };
        journal::save(&arena.join("verified.json"), &record)?;
        stage(c, w, "eject_unmounting", &())
    }

    fn offline(path: &Path, link: &[u8]) -> Result<bool> {
        if mounted(path)? {
            return Ok(false);
        }
        let mut entries = fs::read_dir(path)?;
        let Some(entry) = entries.next().transpose()? else {
            return Ok(false);
        };
        Ok(entry.file_name() == ".git"
            && entry.file_type()?.is_file()
            && entries.next().transpose()?.is_none()
            && fs::read(entry.path())? == link)
    }

    fn checked(record: &Verified, w: &WorkspaceHandle, arena: &Path) -> Result<()> {
        ensure!(
            arena.canonicalize()? == arena
                && !mounted(arena)?
                && record.workspace_id == w.workspace_id
                && record.operation_id == w.operation_id,
            "eject staging identity changed"
        );
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        ensure!(
            boot != record.boot
                || fs::read_link("/proc/self/ns/mnt")?.to_string_lossy() == record.namespace,
            "eject belongs to a different mount namespace"
        );
        Ok(())
    }

    fn swap(a: &Path, b: &Path) -> Result<()> {
        let a = CString::new(a.as_os_str().as_bytes())?;
        let b = CString::new(b.as_os_str().as_bytes())?;
        // SAFETY: renameat2 takes two NUL-terminated paths and does not retain either pointer.
        if unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        } != 0
        {
            return Err(Error::last_os_error())
                .context("exchange candidate and offline mountpoint");
        }
        Ok(())
    }

    pub(super) fn convert(
        c: &GitContext,
        w: &mut WorkspaceHandle,
        can_refresh: bool,
    ) -> Result<()> {
        if w.lifecycle == "eject_copying" {
            copy(c, w)?;
        }
        let arena = archive_dir(w)?;
        let r: Verified = journal::read(&arena.join("verified.json"))?;
        checked(&r, w, &arena)?;
        let candidate = arena.join("checkout");
        let meta = w.git_admin_dir.join("simgit-overlay");
        let saved = arena.join("overlay.json");
        let pointer = fs::read(r.upper.join(".git"))?;
        if w.lifecycle == "eject_unmounting" {
            ensure!(
                worktree::registered_upper(&c.common_dir, &w.path)? == r.upper,
                "overlay upper changed"
            );
            if mounted(&w.path)? {
                preflight(c, w)?;
                if originals(w, &r.upper)? != r.originals
                    || inspect(&w.path, false, false)?.0 != r.view
                {
                    stage(c, w, "eject_copying", &())?;
                    ensure!(
                        can_refresh,
                        "workspace still changing; stop writers and retry cowtree eject"
                    );
                    // The refreshed operation has a separate receipt and staging directory.
                    return convert(c, w, false);
                }
            }
            ensure!(
                stat_id(&candidate)? == r.candidate
                    && inspect(&candidate, false, false)?.0 == r.view,
                "candidate changed"
            );
            if !offline(&w.path, &pointer)? {
                worktree::deactivate_registered(&c.common_dir, &w.path)?;
            }
            ensure!(
                offline(&w.path, &pointer)?,
                "offline mountpoint changed after unmount"
            );
            if originals(w, &r.upper)? != r.originals {
                // A writer in an inherited mount completed after the first
                // copy. Once its connection is gone, recopy the final view.
                worktree::restore_deactivated(&c.common_dir, &w.path)?;
                stage(c, w, "eject_copying", &())?;
                ensure!(can_refresh, "workspace changed again; retry cowtree eject");
                return convert(c, w, false);
            }
            stage(c, w, "eject_swapping", &())?;
        }
        ensure!(
            w.lifecycle == "eject_swapping",
            "unexpected overlay eject phase"
        );
        ensure!(
            originals(w, &r.upper)? == r.originals,
            "upper or Git index changed; preserved {:?}",
            r.upper
        );
        if stat_id(&candidate)? == r.candidate {
            ensure!(
                offline(&w.path, &pointer)? && inspect(&candidate, false, false)?.0 == r.view,
                "foreign offline data or modified candidate"
            );
            swap(&candidate, &w.path)?;
            File::open(&arena)?.sync_all()?;
            File::open(w.path.parent().unwrap())?.sync_all()?;
        }
        ensure!(
            stat_id(&w.path)? == r.candidate
                && offline(&candidate, &pointer)?
                && inspect(&w.path, false, false)?.0 == r.view
                && originals(w, &r.upper)? == r.originals,
            "exchanged checkout, underlying mountpoint, upper or index changed; retained both versions"
        );
        verify_registration(c, w)?;
        match fs::read(&meta) {
            Ok(bytes) => {
                ensure!(hash(&bytes) == r.marker_hash, "overlay marker changed");
                journal::write(&saved, &bytes)?;
                fs::remove_file(&meta)?;
                File::open(&w.git_admin_dir)?.sync_all()?;
            }
            Err(e)
                if e.kind() == ErrorKind::NotFound && hash(&fs::read(&saved)?) == r.marker_hash => {
            }
            Err(e) => return Err(e.into()),
        }
        stage(c, w, "eject_unlocking", &())
    }
}
