use anyhow::{Result, bail};
use std::{
    collections::HashSet,
    fs,
    io::{Read, Seek, SeekFrom},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

pub struct Inventory {
    pub logical: u64,
    pub allocated: u64,
    pub stamp: blake3::Hash,
    files: Vec<(PathBuf, u64)>,
}

impl Inventory {
    pub fn scan(root: &Path) -> Result<Self> {
        Self::scan_with_checkpoint(root, || Ok(()))
    }

    pub fn scan_with_checkpoint(root: &Path, checkpoint: impl Fn() -> Result<()>) -> Result<Self> {
        let device = fs::symlink_metadata(root)?.dev();
        let mut seen = HashSet::new();
        let mut files = Vec::new();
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
                    if meta.size() > 0 {
                        files.push((item.into_path(), meta.size()));
                    }
                }
            }
        }
        Ok(Self {
            logical,
            allocated,
            stamp: stamp.finalize(),
            files,
        })
    }

    pub fn estimate(&self, level: i32) -> Result<Estimate> {
        const BLOCK: usize = 128 * 1024;
        const SAMPLES: u64 = 128;

        let mut input = 0u64;
        let mut output = 0u64;
        let mut buffer = vec![0; BLOCK];
        if self.logical <= (BLOCK as u64) * SAMPLES {
            let mut compressed = Vec::new();
            let mut encoder = zstd::stream::write::Encoder::new(&mut compressed, level)?;
            for (path, _) in &self.files {
                input += std::io::copy(&mut fs::File::open(path)?, &mut encoder)?;
            }
            encoder.finish()?;
            output = compressed.len() as u64;
        } else {
            let mut files = self.files.iter();
            let mut current = files.next().unwrap();
            let mut start = 0;
            for sample in 0..SAMPLES {
                let position = ((2 * sample + 1) as u128 * self.logical as u128
                    / (2 * SAMPLES) as u128) as u64;
                while position >= start + current.1 {
                    start += current.1;
                    current = files.next().unwrap();
                }
                let length = current.1.min(BLOCK as u64) as usize;
                let offset = (position - start)
                    .saturating_sub(length as u64 / 2)
                    .min(current.1 - length as u64);
                let mut file = fs::File::open(&current.0)?;
                file.seek(SeekFrom::Start(offset))?;
                file.read_exact(&mut buffer[..length])?;
                input += length as u64;
                output += zstd::bulk::compress(&buffer[..length], level)?.len() as u64;
            }
        }
        let packed = if input == 0 {
            0
        } else {
            ((self.logical as u128 * output as u128) / input as u128) as u64
        };
        Ok(Estimate {
            logical: self.logical,
            allocated: self.allocated,
            sampled: input,
            packed,
        })
    }
}

pub struct Estimate {
    pub logical: u64,
    pub allocated: u64,
    pub sampled: u64,
    pub packed: u64,
}
