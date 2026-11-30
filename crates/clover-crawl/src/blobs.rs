//! Content-addressed raw blob store: `<dir>/<first 2 hex>/<blake3 hex>.zst`, zstd-compressed.
//!
//! Blobs are immutable; a write goes to a temp file in the target directory and is renamed
//! into place, so a reader never sees a partial blob. Which blobs are still referenced is
//! tracked by the SQLite store (`contracts.state_blob`, `contracts.code_blob`).

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};

/// zstd's default level: fast enough to keep up with the crawl.
const LEVEL: i32 = 3;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct Blobs {
    dir: PathBuf,
}

/// Number of blobs and their compressed size on disk.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BlobStats {
    pub count: u64,
    pub bytes: u64,
}

pub fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn check_hash(hash: &str) -> Result<()> {
    if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        bail!("not a blob hash: {hash:?}");
    }
    Ok(())
}

impl Blobs {
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self {
            dir: dir.to_path_buf(),
        })
    }

    fn path(&self, hash: &str) -> PathBuf {
        self.dir.join(&hash[..2]).join(format!("{hash}.zst"))
    }

    /// Store `bytes`; returns its hash and whether it was newly written.
    pub fn put(&self, bytes: &[u8]) -> Result<(String, bool)> {
        let hash = hash(bytes);
        let path = self.path(&hash);
        if path.exists() {
            return Ok((hash, false));
        }
        let parent = path.parent().expect("blob path has a parent");
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        let compressed = zstd::bulk::compress(bytes, LEVEL).context("compressing blob")?;
        let temp = parent.join(format!(
            ".{hash}.{}.{}.tmp",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let write = || -> std::io::Result<()> {
            let mut f = fs::File::create(&temp)?;
            f.write_all(&compressed)?;
            f.sync_all()?;
            fs::rename(&temp, &path)
        };
        if let Err(e) = write() {
            let _ = fs::remove_file(&temp);
            return Err(e).with_context(|| format!("writing blob {}", path.display()));
        }
        Ok((hash, true))
    }

    /// The bytes of a stored blob, verified against its hash.
    pub fn get(&self, hash: &str) -> Result<Vec<u8>> {
        check_hash(hash)?;
        let path = self.path(hash);
        let compressed = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let bytes = zstd::stream::decode_all(compressed.as_slice())
            .with_context(|| format!("decompressing {}", path.display()))?;
        if self::hash(&bytes) != hash {
            bail!("blob {} is corrupt: content hash mismatch", path.display());
        }
        Ok(bytes)
    }

    pub fn delete(&self, hash: &str) -> Result<()> {
        check_hash(hash)?;
        let path = self.path(hash);
        fs::remove_file(&path).with_context(|| format!("deleting {}", path.display()))
    }

    pub fn exists(&self, hash: &str) -> Result<bool> {
        check_hash(hash)?;
        Ok(self.path(hash).exists())
    }

    pub fn stats(&self) -> Result<BlobStats> {
        let mut stats = BlobStats::default();
        for shard in
            fs::read_dir(&self.dir).with_context(|| format!("listing {}", self.dir.display()))?
        {
            let shard = shard?;
            if !shard.file_type()?.is_dir() {
                continue;
            }
            for entry in fs::read_dir(shard.path())? {
                let entry = match entry {
                    Ok(e) => e,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                };
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.') || !name.ends_with(".zst") {
                    continue;
                }
                stats.count += 1;
                stats.bytes += entry.metadata()?.len();
            }
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_delete() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Blobs::open(dir.path()).unwrap();
        let data = b"clover clover clover clover".repeat(100);
        let (h, new) = blobs.put(&data).unwrap();
        assert!(new);
        assert_eq!(h, hash(&data));
        assert!(dir.path().join(&h[..2]).join(format!("{h}.zst")).is_file());
        assert_eq!(blobs.put(&data).unwrap(), (h.clone(), false));
        assert_eq!(blobs.get(&h).unwrap(), data);
        let stats = blobs.stats().unwrap();
        assert_eq!(stats.count, 1);
        assert!(stats.bytes < data.len() as u64);
        blobs.delete(&h).unwrap();
        assert!(!blobs.exists(&h).unwrap());
        assert!(blobs.get(&h).is_err());
        assert!(blobs.get("../etc").is_err());
    }
}
