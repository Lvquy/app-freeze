use anyhow::{Result, bail};
use std::{
    collections::HashSet,
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};
use walkdir::WalkDir;

pub struct Inventory {
    pub logical: u64,
    pub allocated: u64,
    pub stamp: blake3::Hash,
}

impl Inventory {
    pub fn scan_with_checkpoint(root: &Path, checkpoint: impl Fn() -> Result<()>) -> Result<Self> {
        let device = fs::symlink_metadata(root)?.dev();
        let mut seen = HashSet::new();
        let mut logical = 0u64;
        let mut allocated = 0u64;
        let mut stamp = blake3::Hasher::new();
        for item in WalkDir::new(root).sort_by_file_name() {
            checkpoint()?;
            let item = item?;
            let meta = fs::symlink_metadata(item.path())?;
            if meta.dev() != device {
                bail!("Có hệ thống tệp khác bên trong {}", item.path().display());
            }
            if !meta.is_dir() && !meta.is_file() && !meta.is_symlink() {
                bail!("Không hỗ trợ tệp đặc biệt {}", item.path().display());
            }
            let relative = item.path().strip_prefix(root)?.as_os_str().as_bytes();
            stamp.update(&(relative.len() as u64).to_le_bytes());
            stamp.update(relative);
            for value in [
                meta.dev(),
                meta.ino(),
                meta.mode() as u64,
                meta.nlink(),
                meta.size(),
                meta.mtime() as u64,
                meta.mtime_nsec() as u64,
                meta.ctime() as u64,
                meta.ctime_nsec() as u64,
            ] {
                stamp.update(&value.to_le_bytes());
            }
            if seen.insert(meta.ino()) {
                allocated = allocated.saturating_add(meta.blocks().saturating_mul(512));
                if meta.is_file() {
                    logical = logical.saturating_add(meta.size());
                }
            }
        }
        Ok(Self {
            logical,
            allocated,
            stamp: stamp.finalize(),
        })
    }
}
