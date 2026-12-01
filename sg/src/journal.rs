//! Durability primitives shared by the repository journal and snapshot seals.
use anyhow::{ensure, Context, Result};
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(crate) fn directory(path: &Path) -> Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let parent = path.parent().context("missing parent directory")?;
    directory(parent)?;
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => File::open(parent)?.sync_all()?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub(crate) fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing journal directory")?;
    directory(parent)?;
    let temp = parent.join(format!(".{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.with_context(|| format!("publish {}", path.display()))
}

pub(crate) fn save(path: &Path, v: &impl Serialize) -> Result<()> {
    write(path, &serde_json::to_vec_pretty(v)?)
}

pub(crate) fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_slice(&fs::read(path).with_context(|| format!("read {}", path.display()))?)
        .with_context(|| format!("decode {}", path.display()))
}

pub(crate) fn lock(path: &Path) -> Result<File> {
    directory(path.parent().context("invalid lock path")?)?;
    Ok(OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)?)
}

// Persist common paths legibly while round-tripping every Unix filename.
pub(crate) mod path {
    use super::*;
    pub fn serialize<S: Serializer>(p: &Path, s: S) -> Result<S::Ok, S::Error> {
        if let Some(name) = p.to_str() {
            s.serialize_str(name)
        } else {
            s.serialize_bytes(p.as_os_str().as_bytes())
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Name {
            Text(String),
            Bytes(Vec<u8>),
        }
        let p = match Name::deserialize(d)? {
            Name::Text(s) => PathBuf::from(s),
            Name::Bytes(b) => PathBuf::from(OsStr::from_bytes(&b)),
        };
        if p.as_os_str().as_bytes().contains(&0) {
            return Err(de::Error::custom("NUL in path"));
        }
        Ok(p)
    }
}

pub(crate) fn checked_uuid(s: &str) -> Result<()> {
    ensure!(
        Uuid::parse_str(s)?.to_string() == s,
        "invalid workspace identity"
    );
    Ok(())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut out, "{byte:02x}").unwrap();
    }
    out
}
