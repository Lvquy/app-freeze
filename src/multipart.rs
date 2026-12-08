use super::{
    Entry, ICON, MANIFEST, Progress, Vault, check_data, checked_source, extract, macos,
    pack_command, sync_directory, sync_tree, tar, temporary, verify_tar,
};
use crate::{freeze_control::FreezeControl, inventory::Inventory};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, Metadata},
    io::{self, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
};

const DIRECTORY_ARCHIVE: &str = "directories.tar.zst";
const HEADROOM: u64 = 16 * 1024 * 1024;

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Split {
    level: i32,
    threads: u32,
    directories: Archive,
    pub(super) parts: Vec<Part>,
    pub(super) frozen: bool,
    pub(super) restoring: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Part {
    files: Vec<Leaf>,
    logical: u64,
    allocated: u64,
    archive: Option<Archive>,
    restored: bool,
}

#[derive(Clone, Deserialize, Serialize)]
struct Leaf {
    path: PathBuf,
    device: u64,
    inode: u64,
    links: u64,
    size: u64,
    mode: u32,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
    digest: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Archive {
    packed: u64,
    archive_hash: String,
    tar_hash: String,
}

impl Part {
    pub(super) fn archived(&self) -> bool {
        self.archive.is_some() && !self.restored
    }
}

impl Split {
    pub(super) fn check(&self) -> Result<()> {
        ensure!(
            (2..=64).contains(&self.parts.len()),
            "Số phần trong bản lưu không hợp lệ."
        );
        let mut paths = BTreeSet::new();
        for part in &self.parts {
            ensure!(!part.files.is_empty(), "Bản lưu có phần trống.");
            for file in &part.files {
                ensure!(
                    file.path
                        .components()
                        .all(|item| matches!(item, Component::Normal(_)))
                        && !file.path.as_os_str().is_empty()
                        && paths.insert(&file.path),
                    "Đường dẫn tệp trong bản lưu không hợp lệ."
                );
            }
        }
        Ok(())
    }
}

impl Leaf {
    fn new(path: PathBuf, metadata: &Metadata) -> Self {
        Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
            links: metadata.nlink(),
            size: metadata.size(),
            mode: metadata.mode(),
            mtime: metadata.mtime(),
            mtime_ns: metadata.mtime_nsec(),
            ctime: metadata.ctime(),
            ctime_ns: metadata.ctime_nsec(),
            digest: None,
        }
    }

    fn matches(&self, metadata: &Metadata, strict: bool) -> bool {
        self.device == metadata.dev()
            && self.inode == metadata.ino()
            && self.size == metadata.size()
            && self.mode == metadata.mode()
            && self.mtime == metadata.mtime()
            && self.mtime_ns == metadata.mtime_nsec()
            && (!strict || self.links == metadata.nlink())
            && (!strict
                || (self.ctime == metadata.ctime() && self.ctime_ns == metadata.ctime_nsec()))
    }

    fn check_source(&self, root: &Path, strict: bool) -> Result<PathBuf> {
        let path = root.join(&self.path);
        ensure!(
            path.parent().unwrap().canonicalize()? == path.parent().unwrap()
                && self.matches(&fs::symlink_metadata(&path)?, strict),
            "Tệp đã thay đổi: {}",
            path.display()
        );
        Ok(path)
    }
}

impl Vault {
    pub(super) fn freeze_split(
        &self,
        requested: &Path,
        count: usize,
        level: i32,
        threads: u32,
        progress: Progress<'_>,
        control: Option<&FreezeControl>,
    ) -> Result<(Entry, Option<String>)> {
        ensure!((2..=64).contains(&count), "Số phần phải từ 2 đến 64.");
        let original = checked_source(requested)?;
        ensure!(
            !(self.root.starts_with(&original) || original.starts_with(&self.root)),
            "Mục đã chọn trùng vị trí kho."
        );
        macos::ensure_inactive(&original)?;
        progress("Đang lập kế hoạch chia phần", 0, 0);
        let snapshot = Inventory::scan_with_checkpoint(&original, || checkpoint(control))?;
        let metadata = fs::symlink_metadata(&original)?;
        let signed = macos::verifies_signature(&original);
        let (directories, parts) = plan(&original, metadata.dev(), count, control)?;
        let staging = temporary(&self.root, ".building-")?;
        let id = format!(
            "app-{}",
            staging
                .path()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .trim_start_matches(".building-")
        );
        let settings = Pack {
            level,
            threads,
            progress,
            control,
        };
        let directory_archive = write_archive(
            &original,
            &staging.path().join(DIRECTORY_ARCHIVE),
            directories.iter().map(PathBuf::as_path),
            0,
            &settings,
        )?;
        let entry = Entry {
            version: 2,
            id,
            original,
            logical: snapshot.logical,
            allocated: snapshot.allocated,
            packed: directory_archive.packed,
            estimated_saved: 0,
            archive_hash: String::new(),
            tar_hash: String::new(),
            device: metadata.dev(),
            inode: metadata.ino(),
            signed,
            split: Some(Split {
                level,
                threads,
                directories: directory_archive,
                parts,
                frozen: false,
                restoring: false,
            }),
        };
        if let Some(icon) = macos::icon_png(&entry.original) {
            let mut file = File::create(staging.path().join(ICON))?;
            file.write_all(&icon)?;
            file.sync_all()?;
        }
        write_entry(staging.path(), &entry)?;
        ensure!(
            Inventory::scan_with_checkpoint(&entry.original, || checkpoint(control))?.stamp
                == snapshot.stamp,
            "Thư mục nguồn đã thay đổi khi lập kế hoạch."
        );
        macos::ensure_inactive(&entry.original)?;
        checkpoint(control)?;
        let record = self.root.join(&entry.id);
        macos::rename_exclusive(staging.path(), &record)?;
        sync_directory(&self.root)?;
        let id = entry.id.clone();
        match self.finish_split(entry, progress, control) {
            Ok(entry) => Ok((entry, None)),
            Err(error) => {
                let entry = self.entry(&id)?;
                let message = if error.is::<crate::freeze_control::FreezeCancelled>() {
                    "Đã dừng đóng băng.".to_owned()
                } else {
                    format!("{error:#}")
                };
                Ok((
                    entry,
                    Some(format!(
                        "{message} Mở Bản lưu để tiếp tục hoặc khôi phục {id}."
                    )),
                ))
            }
        }
    }

    pub(super) fn finish_split(
        &self,
        mut entry: Entry,
        progress: Progress<'_>,
        control: Option<&FreezeControl>,
    ) -> Result<Entry> {
        let pending = entry.pending();
        let record = self.root.join(&entry.id);
        let split = entry.split.as_ref().unwrap();
        ensure!(
            !split.restoring && !split.frozen,
            "Bản lưu này không có lượt đóng băng đang dở."
        );
        checkpoint(control)?;
        ensure!(
            entry.original.parent().unwrap().canonicalize()? == entry.original.parent().unwrap(),
            "Đường dẫn cha đã đổi."
        );
        if !pending.exists() {
            ensure!(
                is_original(&entry, &entry.original),
                "Không tìm thấy thư mục gốc của bản lưu."
            );
            macos::ensure_inactive(&entry.original)?;
            macos::rename_exclusive(&entry.original, &pending)?;
            sync_directory(pending.parent().unwrap())?;
        }
        ensure!(
            is_original(&entry, &pending),
            "Thư mục tạm của bản lưu đã thay đổi."
        );
        macos::ensure_inactive(&entry.original)?;
        macos::ensure_inactive(&pending)?;
        let total = split.parts.len();
        let level = split.level;
        let threads = split.threads;
        let same_volume = macos::same_volume(&pending, &record)?;
        for index in 0..total {
            checkpoint(control)?;
            let phase = |stage: &str, done, bytes| {
                progress(
                    &format!("Phần {}/{total} · {stage}", index + 1),
                    done,
                    bytes,
                );
            };
            let archive = part_path(&record, index);
            let part = &entry.split.as_ref().unwrap().parts[index];
            if let Some(existing) = &part.archive {
                // A crash may have interrupted removal. Only re-read the archive if originals remain.
                if originals_remain(&pending, part)? {
                    verify_archive(&archive, existing, &phase)?;
                }
            } else {
                let mut files = part.files.clone();
                phase("Đang xác minh tệp nguồn", 0, 0);
                for leaf in &mut files {
                    let path = leaf.check_source(&pending, true)?;
                    leaf.digest = Some(digest(&path, control)?);
                }
                let settings = Pack {
                    level,
                    threads,
                    progress: &phase,
                    control,
                };
                let archive_info = write_archive(
                    &pending,
                    &archive,
                    files.iter().map(|leaf| leaf.path.as_path()),
                    part.logical,
                    &settings,
                )
                .with_context(|| format!("Không lưu được phần {}/{}", index + 1, total))?;
                verify_part_payload(&archive, &files, control)?;
                for leaf in &files {
                    leaf.check_source(&pending, true)?;
                }
                let part = &mut entry.split.as_mut().unwrap().parts[index];
                part.files = files;
                entry.packed = entry.packed.saturating_add(archive_info.packed);
                part.archive = Some(archive_info);
                // The verified archive and its journal entry must both persist before unlinking originals.
                write_entry(&record, &entry)?;
            }
            checkpoint(control)?;
            phase("Đang dọn tệp của phần đã xác minh", 0, 0);
            let part = &entry.split.as_ref().unwrap().parts[index];
            remove_originals(&pending, part)?;
            progress(
                &format!("Đã lưu phần {}/{total}", index + 1),
                (index + 1) as u64,
                total as u64,
            );
        }
        let split = entry.split.as_mut().unwrap();
        split.frozen = true;
        let moved = split.parts.iter().map(|part| part.allocated).sum::<u64>();
        entry.estimated_saved = if same_volume {
            moved.saturating_sub(entry.packed)
        } else {
            moved
        };
        write_entry(&record, &entry)?;
        Ok(entry)
    }

    pub(super) fn verify_split(&self, entry: &Entry, progress: Progress<'_>) -> Result<()> {
        let record = self.root.join(&entry.id);
        let split = entry.split.as_ref().unwrap();
        verify_archive(
            &record.join(DIRECTORY_ARCHIVE),
            &split.directories,
            progress,
        )?;
        for (index, part) in split.parts.iter().enumerate() {
            if part.restored || part.archive.is_none() {
                ensure!(
                    is_original(entry, &entry.pending()),
                    "Thiếu dữ liệu chưa đóng băng hoặc đã ghép."
                );
                if part.restored {
                    verify_files(&entry.pending(), part)?;
                }
            } else if let Some(archive) = &part.archive {
                verify_archive(&part_path(&record, index), archive, progress)?;
            }
        }
        Ok(())
    }

    pub(super) fn restore_split(
        &self,
        mut entry: Entry,
        launch: bool,
        progress: Progress<'_>,
    ) -> Result<(Entry, Option<String>)> {
        ensure!(!launch || entry.is_app(), "Chỉ mở trực tiếp được gói .app.");
        let pending = entry.pending();
        let record = self.root.join(&entry.id);
        let parent = entry.original.parent().unwrap();
        ensure!(parent.canonicalize()? == parent, "Đường dẫn cha đã đổi.");
        if fs::symlink_metadata(&entry.original).is_ok() {
            let split = entry.split.as_ref().unwrap();
            ensure!(
                !pending.exists()
                    && is_original(&entry, &entry.original)
                    && split
                        .parts
                        .iter()
                        .all(|part| part.archive.is_none() || part.restored),
                "Đường dẫn đích đã có dữ liệu."
            );
            return Ok(self.finish_split_restore(entry, &record, launch));
        }
        ensure!(
            is_original(&entry, &pending),
            "Thiếu thư mục ghép của bản lưu {}.",
            entry.id
        );
        macos::ensure_inactive(&entry.original)?;
        macos::ensure_inactive(&pending)?;
        entry.split.as_mut().unwrap().restoring = true;
        write_entry(&record, &entry)?;
        let count = entry.split.as_ref().unwrap().parts.len();
        for index in 0..count {
            let part = &entry.split.as_ref().unwrap().parts[index];
            let path = part_path(&record, index);
            let Some(archive) = &part.archive else {
                continue;
            };
            if !part.restored {
                let phase = |stage: &str, done, total| {
                    progress(
                        &format!("Ghép phần {}/{count} · {stage}", index + 1),
                        done,
                        total,
                    )
                };
                let required = missing_bytes(&pending, part)?;
                ensure!(
                    required == 0
                        || fs2::available_space(parent)? >= required.saturating_add(HEADROOM),
                    "Cần thêm chỗ trống để ghép phần {}/{}. Dữ liệu đã ghép vẫn được giữ.",
                    index + 1,
                    count
                );
                let mut input = check_data(&path, archive.packed, &archive.archive_hash, &phase)?;
                phase("Đang giải nén", 0, 0);
                extract(&mut input, &pending, true)?;
                verify_files(&pending, part)?;
                sync_files(&pending, part)?;
                entry.split.as_mut().unwrap().parts[index].restored = true;
                write_entry(&record, &entry)?;
            } else {
                verify_files(&pending, part)?;
            }
            // Reclaim this part before expanding the next. Reopening uses the persisted restore marker.
            match fs::remove_file(&path) {
                Ok(()) => sync_directory(&record)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let dirs = &entry.split.as_ref().unwrap().directories;
        let mut input = check_data(
            &record.join(DIRECTORY_ARCHIVE),
            dirs.packed,
            &dirs.archive_hash,
            progress,
        )?;
        progress("Đang khôi phục metadata thư mục", 0, 0);
        extract(&mut input, &pending, false)?;
        ensure!(
            !entry.signed || macos::verifies_signature(&pending),
            "Chữ ký ứng dụng sau khi ghép không hợp lệ."
        );
        sync_tree(&pending)?;
        macos::rename_exclusive(&pending, &entry.original)?;
        sync_directory(parent)?;
        Ok(self.finish_split_restore(entry, &record, launch))
    }

    fn finish_split_restore(
        &self,
        entry: Entry,
        record: &Path,
        launch: bool,
    ) -> (Entry, Option<String>) {
        let mut warnings = Vec::new();
        if let Err(error) = self.retire(&entry, record) {
            warnings.push(format!("Đã khôi phục, chưa dọn được kho. {error:#}"));
        }
        if launch && let Err(error) = macos::launch(&entry.original) {
            warnings.push(format!("{error:#}"));
        }
        (entry, (!warnings.is_empty()).then(|| warnings.join(" ")))
    }
}

pub(super) fn is_original(entry: &Entry, path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_dir() && metadata.dev() == entry.device && metadata.ino() == entry.inode
    })
}

fn checkpoint(control: Option<&FreezeControl>) -> Result<()> {
    control.map_or(Ok(()), FreezeControl::checkpoint)
}

fn plan(
    root: &Path,
    device: u64,
    count: usize,
    control: Option<&FreezeControl>,
) -> Result<(Vec<PathBuf>, Vec<Part>)> {
    let mut directories = Vec::new();
    let mut groups = BTreeMap::<u64, (u64, u64, Vec<Leaf>)>::new();
    for item in walkdir::WalkDir::new(root) {
        checkpoint(control)?;
        let item = item?;
        let metadata = fs::symlink_metadata(item.path())?;
        ensure!(metadata.dev() == device, "Thư mục có ổ đĩa lồng bên trong.");
        let relative = item.path().strip_prefix(root)?.to_owned();
        if metadata.is_dir() {
            directories.push(relative);
            continue;
        }
        ensure!(
            metadata.is_file() || metadata.is_symlink(),
            "Kiểu tệp không hỗ trợ."
        );
        let group = groups.entry(metadata.ino()).or_insert_with(|| {
            (
                if metadata.is_file() {
                    metadata.size()
                } else {
                    0
                },
                metadata.blocks().saturating_mul(512),
                Vec::new(),
            )
        });
        group.2.push(Leaf::new(relative, &metadata));
    }
    ensure!(
        groups.len() >= count,
        "Chỉ có {} nhóm tệp độc lập để chia. Hãy nhập số phần nhỏ hơn.",
        groups.len()
    );
    for (_, _, files) in groups.values() {
        ensure!(
            files.len() as u64 == files[0].links,
            "Tệp có liên kết cứng nằm ngoài mục đã chọn: {}",
            files[0].path.display()
        );
    }
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_by_key(|group| std::cmp::Reverse(group.0));
    let mut parts = vec![
        Part {
            files: vec![],
            logical: 0,
            allocated: 0,
            archive: None,
            restored: false
        };
        count
    ];
    for (logical, allocated, files) in groups {
        let target = parts
            .iter_mut()
            .min_by_key(|part| (part.logical, part.files.len()))
            .unwrap();
        target.logical = target.logical.saturating_add(logical);
        target.allocated = target.allocated.saturating_add(allocated);
        target.files.extend(files);
    }
    parts.sort_by_key(|part| part.logical);
    Ok((directories, parts))
}

fn write_entry(record: &Path, entry: &Entry) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(record)?;
    serde_json::to_writer(&mut temp, entry)?;
    temp.as_file().sync_all()?;
    temp.persist(record.join(MANIFEST))?;
    sync_directory(record)
}

fn part_path(record: &Path, index: usize) -> PathBuf {
    record.join(format!("part-{:02}.tar.zst", index + 1))
}

struct Pack<'a> {
    level: i32,
    threads: u32,
    progress: Progress<'a>,
    control: Option<&'a FreezeControl>,
}

fn write_archive<'a>(
    root: &Path,
    destination: &Path,
    paths: impl Iterator<Item = &'a Path>,
    size: u64,
    settings: &Pack<'_>,
) -> Result<Archive> {
    let directory = destination.parent().unwrap();
    ensure!(
        fs2::available_space(directory)? > HEADROOM,
        "Kho sắp hết chỗ trống."
    );
    let mut list = tempfile::NamedTempFile::new_in(directory)?;
    for path in paths {
        list.write_all(b"./")?;
        list.write_all(path.as_os_str().as_bytes())?;
        list.write_all(b"\0")?;
    }
    list.flush()?;
    // Discard only an unpublished archive left by an interrupted attempt at this part.
    match fs::remove_file(destination) {
        Ok(()) => sync_directory(directory)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let temp = tempfile::NamedTempFile::new_in(directory)?;
    let mut command = tar();
    command
        .args([
            "-cf",
            "-",
            "--mac-metadata",
            "--fflags",
            "--one-file-system",
            "--no-recursion",
            "-C",
        ])
        .arg(root)
        .args(["--null", "-T"])
        .arg(list.path());
    let (tar_hash, archive_hash) = pack_command(
        command,
        temp.path(),
        settings.level,
        settings.threads,
        size,
        settings.progress,
        settings.control,
    )?;
    let packed = fs::metadata(temp.path())?.len();
    verify_tar(
        temp.path(),
        &tar_hash,
        packed,
        settings.progress,
        settings.control,
    )?;
    temp.persist(destination)?;
    sync_directory(directory)?;
    Ok(Archive {
        packed,
        archive_hash: archive_hash.to_hex().to_string(),
        tar_hash: tar_hash.to_hex().to_string(),
    })
}

fn verify_archive(path: &Path, archive: &Archive, progress: Progress<'_>) -> Result<()> {
    check_data(path, archive.packed, &archive.archive_hash, progress)?;
    verify_tar(
        path,
        &archive.tar_hash.parse()?,
        archive.packed,
        progress,
        None,
    )
}

fn digest(path: &Path, control: Option<&FreezeControl>) -> Result<String> {
    let metadata = fs::symlink_metadata(path)?;
    let hash = if metadata.is_symlink() {
        blake3::hash(fs::read_link(path)?.as_os_str().as_bytes())
    } else {
        let mut file = super::open_file(path)?;
        let mut hash = blake3::Hasher::new();
        let mut buffer = vec![0; 1024 * 1024];
        loop {
            use io::Read;
            checkpoint(control)?;
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        hash.finalize()
    };
    Ok(hash.to_hex().to_string())
}

fn verify_part_payload(path: &Path, files: &[Leaf], control: Option<&FreezeControl>) -> Result<()> {
    let decoder = zstd::stream::read::Decoder::new(super::open_file(path)?)?;
    let mut archive = tar::Archive::new(decoder);
    let expected: BTreeMap<_, _> = files
        .iter()
        .map(|file| (file.path.as_path(), file))
        .collect();
    let mut seen = BTreeSet::new();
    let mut buffer = vec![0; 1024 * 1024];
    for entry in archive.entries()? {
        use io::Read;
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let path = path.strip_prefix(".").unwrap_or(&path);
        let Some(file) = expected.get(path) else {
            continue;
        };
        ensure!(
            seen.insert(path.to_owned()),
            "Tệp bị trùng trong bản nén: {}",
            path.display()
        );
        let kind = entry.header().entry_type();
        let expected_symlink = file.mode & libc::S_IFMT as u32 == libc::S_IFLNK as u32;
        let hash = if kind.is_hard_link() {
            let target = entry.link_name()?.context("Thiếu đích liên kết cứng.")?;
            let target = target.strip_prefix(".").unwrap_or(&target);
            ensure!(
                target != path
                    && seen.contains(target)
                    && expected
                        .get(target)
                        .is_some_and(|other| other.inode == file.inode),
                "Liên kết cứng không khớp bản gốc."
            );
            continue;
        } else if kind.is_symlink() && expected_symlink {
            let target = entry.link_name()?.context("Thiếu đích liên kết.")?;
            blake3::hash(target.as_os_str().as_bytes())
        } else {
            ensure!(
                kind.is_file() && !expected_symlink,
                "Kiểu tệp trong bản nén không khớp."
            );
            let mut hash = blake3::Hasher::new();
            loop {
                checkpoint(control)?;
                let count = entry.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hash.update(&buffer[..count]);
            }
            hash.finalize()
        };
        ensure!(
            file.digest.as_deref() == Some(hash.to_hex().as_str()),
            "Nội dung tệp trong bản nén không khớp: {}",
            path.display()
        );
    }
    ensure!(
        seen.len() == expected.len(),
        "Bản nén thiếu tệp, dữ liệu gốc vẫn được giữ."
    );
    Ok(())
}

fn originals_remain(root: &Path, part: &Part) -> Result<bool> {
    for leaf in &part.files {
        match fs::symlink_metadata(root.join(&leaf.path)) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

fn remove_originals(root: &Path, part: &Part) -> Result<()> {
    let mut parents = BTreeSet::new();
    for leaf in &part.files {
        let path = root.join(&leaf.path);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                leaf.check_source(root, false)?;
                fs::remove_file(&path)?;
                parents.insert(path.parent().unwrap().to_owned());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    for parent in parents {
        sync_directory(&parent)?;
    }
    Ok(())
}

fn missing_bytes(root: &Path, part: &Part) -> Result<u64> {
    let mut seen = BTreeSet::new();
    let mut bytes: u64 = 0;
    for leaf in &part.files {
        match fs::symlink_metadata(root.join(&leaf.path)) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if seen.insert(leaf.inode)
                    && leaf.mode & libc::S_IFMT as u32 == libc::S_IFREG as u32
                {
                    bytes = bytes.saturating_add(leaf.size);
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(bytes)
}

fn verify_files(root: &Path, part: &Part) -> Result<()> {
    let mut links = BTreeMap::new();
    for leaf in &part.files {
        let path = root.join(&leaf.path);
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.mode() == leaf.mode
                && metadata.size() == leaf.size
                && leaf.digest.as_deref() == Some(digest(&path, None)?.as_str())
                && *links.entry(leaf.inode).or_insert(metadata.ino()) == metadata.ino(),
            "Không xác minh được tệp đã ghép: {}",
            path.display()
        );
    }
    Ok(())
}

fn sync_files(root: &Path, part: &Part) -> Result<()> {
    let mut parents = BTreeSet::new();
    for leaf in &part.files {
        let path = root.join(&leaf.path);
        if fs::symlink_metadata(&path)?.is_file() {
            super::open_file(&path)?.sync_all()?;
        }
        parents.insert(path.parent().unwrap().to_owned());
    }
    for parent in parents {
        sync_directory(&parent)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_can_retry_after_an_earlier_part_was_already_released() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("Restore sample");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("first"), vec![1; 1024 * 1024]).unwrap();
        fs::write(source.join("second"), vec![2; 1024 * 1024]).unwrap();
        let vault = Vault::open(&fixture.path().join("vault")).unwrap();
        let progress = |_: &str, _: u64, _: u64| {};
        let (entry, warning) = vault
            .freeze_parts(&source, 2, 3, 1, &progress, None)
            .unwrap();
        assert!(warning.is_none());
        let record = vault.root.join(&entry.id);
        let second = part_path(&record, 1);
        let backup = fs::read(&second).unwrap();
        fs::write(&second, b"damaged").unwrap();
        assert!(vault.restore(&entry.id, false, &progress).is_err());
        assert!(!source.exists());
        assert!(!part_path(&record, 0).exists());
        assert_eq!(fs::read_dir(entry.pending()).unwrap().count(), 1);
        fs::write(&second, backup).unwrap();
        vault.restore(&entry.id, false, &progress).unwrap();
        assert_eq!(
            fs::read(source.join("first")).unwrap(),
            vec![1; 1024 * 1024]
        );
        assert_eq!(
            fs::read(source.join("second")).unwrap(),
            vec![2; 1024 * 1024]
        );
    }

    #[test]
    fn split_freeze_resumes_or_restores_after_releasing_first_part() {
        for complete_first in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let source = fixture.path().join("Split sample");
            fs::create_dir(&source).unwrap();
            let data = b"multipart data".repeat(140_000);
            for name in ["first", "second"] {
                fs::write(source.join(name), &data).unwrap();
            }
            let vault = Vault::open(&fixture.path().join("vault")).unwrap();
            let control = FreezeControl::default();
            let (entry, warning) = vault
                .freeze_parts(
                    &source,
                    2,
                    3,
                    1,
                    &|stage, _, _| {
                        if stage == "Đã lưu phần 1/2" {
                            control.cancel();
                        }
                    },
                    Some(&control),
                )
                .unwrap();
            assert!(warning.is_some());
            assert!(!source.exists());
            assert_eq!(fs::read_dir(entry.pending()).unwrap().count(), 1);
            assert!(entry.can_finish());
            vault.verify(&entry.id, &|_, _, _| {}).unwrap();
            if complete_first {
                vault.finish_freeze(&entry.id, &|_, _, _| {}, None).unwrap();
                assert!(fs::read_dir(entry.pending()).unwrap().next().is_none());
            }
            vault.restore(&entry.id, false, &|_, _, _| {}).unwrap();
            for name in ["first", "second"] {
                assert_eq!(fs::read(source.join(name)).unwrap(), data);
            }
            assert!(vault.entries().unwrap().is_empty());
        }
    }
}
