#[path = "multipart.rs"]
mod multipart;

use crate::{freeze_control::FreezeControl, inventory::Inventory, macos};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Seek, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::{Builder, TempDir};

const MANIFEST: &str = "manifest.json";
const ARCHIVE: &str = "app.tar.zst";
pub const ICON: &str = "icon.png";
pub type Progress<'a> = &'a dyn Fn(&str, u64, u64);

#[derive(Clone, Deserialize, Serialize)]
pub struct Entry {
    pub version: u32,
    pub id: String,
    pub original: PathBuf,
    pub logical: u64,
    pub allocated: u64,
    pub packed: u64,
    pub estimated_saved: u64,
    pub archive_hash: String,
    pub tar_hash: String,
    pub device: u64,
    pub inode: u64,
    pub signed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    split: Option<multipart::Split>,
}

impl Entry {
    pub fn is_app(&self) -> bool {
        is_app(&self.original)
    }

    pub fn pending_exists(&self) -> bool {
        fs::symlink_metadata(self.pending()).is_ok()
    }

    pub fn split_status(&self) -> Option<String> {
        let split = self.split.as_ref()?;
        let count = split.parts.iter().filter(|part| part.archived()).count();
        Some(if split.restoring {
            format!(
                "Đang khôi phục · còn {count}/{} phần trong kho",
                split.parts.len()
            )
        } else if split.frozen {
            format!("{} phần", split.parts.len())
        } else {
            format!("Đóng băng dở · {count}/{} phần", split.parts.len())
        })
    }

    pub fn can_finish(&self) -> bool {
        match &self.split {
            Some(split) => !split.frozen && !split.restoring,
            None => self.pending_exists(),
        }
    }

    pub fn can_restore(&self) -> bool {
        !self.original.exists()
            || self.split.as_ref().is_some_and(|_| {
                !self.pending_exists() && multipart::is_original(self, &self.original)
            })
    }

    pub fn counts_towards_savings(&self) -> bool {
        !self.original.exists()
            && match &self.split {
                Some(split) => split.frozen && !split.restoring,
                None => !self.pending_exists(),
            }
    }

    fn pending(&self) -> PathBuf {
        let suffix = if self.split.is_some() && self.is_app() {
            ".pending.app"
        } else {
            ".pending"
        };
        self.original
            .with_file_name(format!(".appfreeze-{}{suffix}", self.id))
    }
}

pub struct Vault {
    root: PathBuf,
}

impl Vault {
    pub fn open(path: &Path) -> Result<Self> {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path)
            .with_context(|| format!("Không thể tạo kho {}", path.display()))?;
        let root = path.canonicalize()?;
        let meta = fs::metadata(&root)?;
        ensure!(
            meta.uid() == unsafe { libc::geteuid() } && meta.permissions().mode() & 0o022 == 0,
            "Kho cần thuộc tài khoản hiện tại và chỉ cho chủ sở hữu quyền ghi."
        );
        Ok(Self { root })
    }

    fn lock(&self) -> Result<File> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.root.join(".lock"))?;
        fs2::FileExt::try_lock_exclusive(&file)
            .context("Kho đang được một tác vụ khác sử dụng.")?;
        Ok(file)
    }

    pub fn entries(&self) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for item in fs::read_dir(&self.root)? {
            let item = item?;
            let name = item.file_name();
            if let Some(id) = name.to_str().filter(|id| valid_id(id))
                && item.file_type()?.is_dir()
            {
                entries.push(self.entry(id)?);
            }
        }
        entries.sort_by(|a, b| a.original.cmp(&b.original).then(a.id.cmp(&b.id)));
        Ok(entries)
    }

    fn entry(&self, id: &str) -> Result<Entry> {
        ensure!(valid_id(id), "Mã bản lưu không hợp lệ.");
        let record = self.root.join(id);
        ensure!(
            fs::symlink_metadata(&record)?.is_dir(),
            "Thư mục bản lưu không hợp lệ."
        );
        let manifest = open_file(&record.join(MANIFEST))?;
        let entry: Entry = serde_json::from_reader(BufReader::new(manifest))
            .with_context(|| format!("Không đọc được bản lưu {id}"))?;
        ensure!(
            entry.id == id
                && matches!((entry.version, &entry.split), (1, None) | (2, Some(_)))
                && entry.original.is_absolute()
                && entry.original.parent().is_some()
                && entry.original.components().all(|part| matches!(
                    part,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )),
            "Manifest của {id} không hợp lệ."
        );
        if let Some(split) = &entry.split {
            split.check()?;
        }
        Ok(entry)
    }

    pub fn freeze_parts(
        &self,
        requested: &Path,
        parts: usize,
        level: i32,
        threads: u32,
        progress: Progress<'_>,
        control: Option<&FreezeControl>,
    ) -> Result<(Entry, Option<String>)> {
        if parts == 1 {
            return self.freeze(requested, level, threads, progress, control);
        }
        let _lock = self.lock()?;
        self.freeze_split(requested, parts, level, threads, progress, control)
    }

    pub fn freeze(
        &self,
        requested: &Path,
        level: i32,
        threads: u32,
        progress: Progress<'_>,
        control: Option<&FreezeControl>,
    ) -> Result<(Entry, Option<String>)> {
        let _lock = self.lock()?;
        let checkpoint = || control.map_or(Ok(()), FreezeControl::checkpoint);
        checkpoint()?;
        let original = checked_source(requested)?;
        ensure!(
            !self.root.starts_with(&original),
            "Kho nằm bên trong thư mục cần nén."
        );
        ensure!(!original.starts_with(&self.root), "Mục đã nằm trong kho.");
        macos::ensure_inactive(&original)?;
        progress("Đang quét dữ liệu", 0, 0);
        let inventory = Inventory::scan_with_checkpoint(&original, checkpoint)?;
        let parent = original
            .parent()
            .context("Không tìm được thư mục cha.")?
            .to_owned();
        let meta = fs::symlink_metadata(&original)?;
        let signed = macos::verifies_signature(&original);
        checkpoint()?;
        let work = temporary(&self.root, ".building-")?;
        let id = format!(
            "app-{}",
            work.path()
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|name| name.strip_prefix(".building-"))
                .context("Không tạo được mã bản lưu.")?
        );
        let archive = work.path().join(ARCHIVE);
        let (tar_hash, archive_hash) = pack(
            &original,
            &archive,
            level,
            threads,
            inventory.logical,
            progress,
            control,
        )?;
        checkpoint()?;
        let packed = fs::metadata(&archive)?.len();
        let same_disk = macos::same_volume(&original, &self.root)?;
        let estimated_saved = if same_disk {
            inventory.allocated.saturating_sub(packed)
        } else {
            inventory.allocated
        };
        ensure!(
            estimated_saved > 0,
            "Bản nén {} không giúp tiết kiệm dung lượng trên ổ nguồn (đang dùng {}).",
            crate::size(packed),
            crate::size(inventory.allocated)
        );
        verify_tar(&archive, &tar_hash, packed, progress, control)?;
        let entry = Entry {
            version: 1,
            id,
            original,
            logical: inventory.logical,
            allocated: inventory.allocated,
            packed,
            estimated_saved,
            archive_hash: archive_hash.to_hex().to_string(),
            tar_hash: tar_hash.to_hex().to_string(),
            device: meta.dev(),
            inode: meta.ino(),
            signed,
            split: None,
        };
        let mut manifest = File::create(work.path().join(MANIFEST))?;
        serde_json::to_writer_pretty(&mut manifest, &entry)?;
        manifest.sync_all()?;
        if let Some(icon) = macos::icon_png(&entry.original) {
            let mut file = File::create(work.path().join(ICON))?;
            file.write_all(&icon)?;
            file.sync_all()?;
        }
        sync_directory(work.path())?;

        progress("Đang kiểm tra thư mục nguồn", 0, 0);
        ensure!(
            Inventory::scan_with_checkpoint(&entry.original, checkpoint)?.stamp == inventory.stamp,
            "Thư mục đã thay đổi trong lúc nén. Hãy đóng ứng dụng và thử lại."
        );
        macos::ensure_inactive(&entry.original)?;
        if let Some(control) = control {
            control.begin_finalizing()?;
        }
        progress("Đang hoàn tất đóng băng", 0, 0);
        let pending = entry.pending();
        let record = self.root.join(&entry.id);
        macos::rename_exclusive(work.path(), &record)?;
        sync_directory(&self.root)?;

        macos::rename_exclusive(&entry.original, &pending).with_context(|| {
            format!(
                "Bản lưu {} đã được giữ trong kho. Hãy kiểm tra đường dẫn gốc.",
                entry.id
            )
        })?;
        let moved = fs::symlink_metadata(&pending)?;
        if moved.dev() != entry.device || moved.ino() != entry.inode {
            macos::rename_exclusive(&pending, &entry.original)?;
            anyhow::bail!(
                "Thư mục gốc đã bị thay thế trong lúc đóng băng. Bản lưu {} vẫn còn.",
                entry.id
            );
        }
        sync_directory(&parent)?;
        progress("Đang dọn bản gốc đã xác minh", 0, 0);
        let warning = clean_pending(&entry).err().map(|e| format!("{e:#}"));
        Ok((entry, warning))
    }

    pub fn verify(&self, id: &str, progress: Progress<'_>) -> Result<Entry> {
        let _lock = self.lock()?;
        let entry = self.entry(id)?;
        if entry.split.is_some() {
            self.verify_split(&entry, progress)?;
            return Ok(entry);
        }
        let archive = self.root.join(id).join(ARCHIVE);
        check_archive(&entry, &archive, progress)?;
        verify_tar(
            &archive,
            &entry.tar_hash.parse()?,
            entry.packed,
            progress,
            None,
        )?;
        Ok(entry)
    }

    pub fn finish_freeze(
        &self,
        id: &str,
        progress: Progress<'_>,
        control: Option<&FreezeControl>,
    ) -> Result<Entry> {
        let _lock = self.lock()?;
        let entry = self.entry(id)?;
        if entry.split.is_some() {
            return self
                .finish_split(entry, progress, control)
                .map_err(|error| {
                    if error.is::<crate::freeze_control::FreezeCancelled>() {
                        anyhow::anyhow!(
                            "Đã dừng. Bạn có thể tiếp tục hoặc khôi phục các phần trong Bản lưu."
                        )
                    } else {
                        error.context("Bản lưu đang dở vẫn có thể tiếp tục hoặc khôi phục")
                    }
                });
        }
        ensure!(entry.pending_exists(), "Không có bản gốc tạm cần dọn.");
        ensure!(
            matches!(fs::symlink_metadata(&entry.original), Err(e) if e.kind() == io::ErrorKind::NotFound),
            "Đường dẫn gốc đang có dữ liệu hoặc không truy cập được."
        );
        let archive = self.root.join(id).join(ARCHIVE);
        check_archive(&entry, &archive, progress)?;
        verify_tar(
            &archive,
            &entry.tar_hash.parse()?,
            entry.packed,
            progress,
            None,
        )?;
        macos::ensure_inactive(&entry.pending())?;
        progress("Đang dọn bản gốc đã xác minh", 0, 0);
        clean_pending(&entry)?;
        Ok(entry)
    }

    pub fn restore(
        &self,
        id: &str,
        launch: bool,
        progress: Progress<'_>,
    ) -> Result<(Entry, Option<String>)> {
        let _lock = self.lock()?;
        let entry = self.entry(id)?;
        if entry.split.is_some() {
            return self.restore_split(entry, launch, progress);
        }
        let destination = &entry.original;
        ensure!(!launch || entry.is_app(), "Chỉ mở trực tiếp được gói .app.");
        ensure!(
            matches!(fs::symlink_metadata(destination), Err(e) if e.kind() == io::ErrorKind::NotFound),
            "Đường dẫn đích đã tồn tại hoặc không truy cập được: {}",
            destination.display()
        );
        let parent = destination
            .parent()
            .context("Không tìm được thư mục cha.")?;
        ensure!(
            parent.canonicalize()? == parent,
            "Đường dẫn cha đã chuyển sang vị trí khác: {}",
            parent.display()
        );
        let record = self.root.join(id);
        let mut archive = check_archive(&entry, &record.join(ARCHIVE), progress)?;
        ensure!(
            fs2::available_space(parent)? >= entry.logical.saturating_add(16 * 1024 * 1024),
            "Ổ đích không đủ chỗ trống để khôi phục {}.",
            crate::size(entry.logical)
        );
        let staging = temporary(parent, ".appfreeze-restore-")?;
        progress("Đang giải nén", 0, 0);
        extract(&mut archive, staging.path(), false)?;
        let restored = staging.path().join(destination.file_name().unwrap());
        ensure!(
            fs::symlink_metadata(&restored)?.is_dir(),
            "Bản giải nén thiếu thư mục gốc."
        );
        ensure!(
            !entry.signed || macos::verifies_signature(&restored),
            "Chữ ký của ứng dụng sau khi giải nén không hợp lệ."
        );
        // Flush the extracted files before replacing the archive with the live directory.
        progress("Đang đồng bộ dữ liệu đã khôi phục", 0, 0);
        sync_tree(&restored)?;
        macos::rename_exclusive(&restored, destination)?;
        sync_directory(parent)?;
        let mut warnings = Vec::new();
        if let Err(error) = self.retire(&entry, &record) {
            warnings.push(format!("Đã khôi phục, bản lưu vẫn còn. {error:#}"));
        }
        if launch && let Err(error) = macos::launch(destination) {
            warnings.push(format!("{error:#}"));
        }
        Ok((entry, (!warnings.is_empty()).then(|| warnings.join(" "))))
    }

    fn retire(&self, entry: &Entry, record: &Path) -> Result<()> {
        clean_pending(entry)?;
        let cleanup = temporary(&self.root, ".restored-")?;
        macos::rename_exclusive(record, &cleanup.path().join(&entry.id))?;
        sync_directory(&self.root)?;
        cleanup.close()?;
        Ok(())
    }
}

pub fn is_app(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
}

pub fn checked_source(requested: &Path) -> Result<PathBuf> {
    ensure!(
        fs::symlink_metadata(requested)?.is_dir(),
        "Hãy chọn gói .app hoặc thư mục thật."
    );
    let path = requested.canonicalize()?;
    let protected = [
        "/",
        "/Applications",
        "/System",
        "/Library",
        "/Users",
        "/Volumes",
        "/private",
        "/usr",
        "/bin",
        "/sbin",
        "/dev",
        "/cores",
        "/opt",
        "/etc",
        "/tmp",
        "/var",
    ];
    let home = crate::home()?;
    ensure!(
        !protected.iter().any(|root| path == Path::new(root))
            && !["/System", "/usr/bin", "/usr/sbin", "/bin", "/sbin", "/dev"]
                .iter()
                .any(|root| path.starts_with(root))
            && !home.starts_with(&path)
            && path != home.join("Library")
            && path != home.join("Applications")
            && !std::env::current_exe()?.canonicalize()?.starts_with(&path)
            && !path.components().any(|part| {
                part.as_os_str()
                    .to_string_lossy()
                    .starts_with(".appfreeze-")
            }),
        "Đường dẫn này được bảo vệ: {}",
        path.display()
    );
    let parent = path.parent().context("Không tìm được thư mục cha.")?;
    ensure!(
        macos::same_volume(&path, parent)?,
        "Hãy chọn thư mục bên trong ổ đĩa."
    );
    Ok(path)
}

fn valid_id(id: &str) -> bool {
    id.len() == 16
        && id.starts_with("app-")
        && id[4..].bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn clean_pending(entry: &Entry) -> Result<()> {
    let pending = entry.pending();
    let meta = match fs::symlink_metadata(&pending) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        meta.is_dir() && meta.dev() == entry.device && meta.ino() == entry.inode,
        "Hãy kiểm tra thư mục còn lại tại {}.",
        pending.display()
    );
    fs::remove_dir_all(&pending)
        .with_context(|| format!("Hãy kiểm tra thư mục còn lại tại {}.", pending.display()))?;
    sync_directory(pending.parent().unwrap())
}

fn temporary(parent: &Path, prefix: &str) -> Result<TempDir> {
    Builder::new()
        .prefix(prefix)
        .rand_bytes(12)
        .tempdir_in(parent)
        .with_context(|| format!("Không thể tạo thư mục tạm trong {}", parent.display()))
}

fn open_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("Không mở được {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "Tệp không hợp lệ: {}",
        path.display()
    );
    Ok(file)
}

fn tar() -> Command {
    let mut command = Command::new("/usr/bin/tar");
    command
        .env_remove("COPYFILE_DISABLE")
        .env_remove("TAR_OPTIONS");
    command
}

fn pack(
    path: &Path,
    archive: &Path,
    level: i32,
    threads: u32,
    logical: u64,
    progress: Progress<'_>,
    control: Option<&FreezeControl>,
) -> Result<(blake3::Hash, blake3::Hash)> {
    let mut command = tar();
    command
        .args([
            "-cf",
            "-",
            "--mac-metadata",
            "--fflags",
            "--one-file-system",
        ])
        .arg("-C")
        .arg(path.parent().unwrap())
        .arg("--")
        .arg(path.file_name().unwrap());
    pack_command(command, archive, level, threads, logical, progress, control)
}

fn pack_command(
    mut command: Command,
    archive: &Path,
    level: i32,
    threads: u32,
    logical: u64,
    progress: Progress<'_>,
    control: Option<&FreezeControl>,
) -> Result<(blake3::Hash, blake3::Hash)> {
    let file = BufWriter::new(File::create(archive)?);
    let budget = fs2::available_space(archive.parent().unwrap())?.saturating_sub(16 * 1024 * 1024);
    let mut encoder = zstd::stream::write::Encoder::new(HashWriter::new(file, budget), level)?;
    encoder.include_checksum(true)?;
    if threads > 1 {
        encoder.multithread(threads)?;
    }
    let log = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log.try_clone()?)
        .spawn()?;
    let input = child.stdout.take().unwrap();
    let result = stream(input, &mut encoder, "Đang nén", logical, progress, control);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let tar_hash = result?;
    tar_status(status, log)?;
    if let Some(control) = control {
        control.checkpoint_with(|| Ok(encoder.flush()?))?;
    }
    let mut compressed = encoder.finish()?;
    compressed.inner.flush()?;
    compressed.inner.get_ref().sync_all()?;
    Ok((tar_hash, compressed.hash.finalize()))
}

fn extract(archive: &mut File, destination: &Path, keep_existing: bool) -> Result<()> {
    let log = tempfile::tempfile()?;
    archive.rewind()?;
    let mut decoder = zstd::stream::read::Decoder::new(archive)?;
    let mut command = tar();
    command.args(["-xpf", "-", "--mac-metadata", "--fflags", "--safe-writes"]);
    if keep_existing {
        command.arg("-k");
    }
    let mut extractor = command
        .arg("-C")
        .arg(destination)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(log.try_clone()?)
        .spawn()?;
    let copied = io::copy(&mut decoder, &mut extractor.stdin.take().unwrap());
    let status = extractor.wait()?;
    tar_status(status, log)?;
    match copied {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            // tar may exit normally after its end marker, before reading the padding.
            io::copy(&mut decoder, &mut io::sink())?;
        }
        result => {
            result?;
        }
    }
    Ok(())
}

fn tar_status(status: std::process::ExitStatus, mut log: File) -> Result<()> {
    // Some metadata failures are reported as warnings even if bsdtar exits successfully.
    log.rewind()?;
    let mut warning = String::new();
    log.take(8 * 1024).read_to_string(&mut warning)?;
    ensure!(
        status.success() && warning.is_empty(),
        "tar ({status}) {}",
        warning.trim()
    );
    Ok(())
}

fn verify_tar(
    path: &Path,
    expected: &blake3::Hash,
    packed: u64,
    progress: Progress<'_>,
    control: Option<&FreezeControl>,
) -> Result<()> {
    progress("Đang kiểm tra luồng giải nén", 0, 0);
    let decoder = zstd::stream::read::Decoder::new(open_file(path)?)?;
    let actual = stream(
        decoder,
        io::sink(),
        "Đang kiểm tra luồng giải nén",
        0,
        progress,
        control,
    )?;
    ensure!(
        actual == *expected,
        "BLAKE3 của dữ liệu giải nén không khớp."
    );
    ensure!(
        fs::metadata(path)?.len() == packed,
        "Kích thước bản lưu đã thay đổi."
    );
    Ok(())
}

fn check_archive(entry: &Entry, path: &Path, progress: Progress<'_>) -> Result<File> {
    check_data(path, entry.packed, &entry.archive_hash, progress)
}

fn check_data(path: &Path, packed: u64, hash: &str, progress: Progress<'_>) -> Result<File> {
    let mut archive = open_file(path)?;
    ensure!(
        archive.metadata()?.len() == packed,
        "Kích thước bản lưu không khớp."
    );
    let digest = stream(
        &mut archive,
        io::sink(),
        "Đang kiểm tra bản lưu",
        packed,
        progress,
        None,
    )?;
    ensure!(
        digest.to_hex().as_str() == hash,
        "Checksum BLAKE3 của bản lưu không khớp."
    );
    Ok(archive)
}

fn stream(
    mut input: impl Read,
    mut output: impl Write,
    stage: &str,
    total: u64,
    progress: Progress<'_>,
    control: Option<&FreezeControl>,
) -> Result<blake3::Hash> {
    progress(stage, 0, total);
    let mut hash = blake3::Hasher::new();
    let mut buffer = vec![0; 1024 * 1024];
    let mut bytes = 0;
    loop {
        if let Some(control) = control {
            control.checkpoint_with(|| Ok(output.flush()?))?;
        }
        let length = input.read(&mut buffer)?;
        if length == 0 {
            break;
        }
        let data = &buffer[..length];
        hash.update(data);
        output.write_all(data)?;
        bytes += length as u64;
        progress(stage, bytes, total);
    }
    Ok(hash.finalize())
}

struct HashWriter<W> {
    inner: W,
    remaining: u64,
    hash: blake3::Hasher,
}

impl<W> HashWriter<W> {
    fn new(inner: W, remaining: u64) -> Self {
        Self {
            inner,
            remaining,
            hash: blake3::Hasher::new(),
        }
    }
}

impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() as u64 > self.remaining {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        let written = self.inner.write(data)?;
        self.remaining -= written as u64;
        self.hash.update(&data[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

fn sync_tree(root: &Path) -> Result<()> {
    for item in walkdir::WalkDir::new(root).contents_first(true) {
        let item = item?;
        if item.file_type().is_file() || item.file_type().is_dir() {
            File::open(item.path())?.sync_all()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::freeze_control::{FreezeCancelled, FreezeState};
    use std::{
        cell::Cell,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn resumes_compression_and_can_cancel_while_paused() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("Pause me");
        fs::create_dir(&source).unwrap();
        let payload = vec![b'P'; 8 * 1024 * 1024];
        fs::write(source.join("data"), &payload).unwrap();
        let vault = Vault::open(&fixture.path().join("vault")).unwrap();
        let control = FreezeControl::default();
        let (send, receive) = mpsc::channel();

        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let pauses = Cell::new(0);
                vault.freeze(
                    &source,
                    6,
                    2,
                    &|stage, done, _| {
                        if stage == "Đang nén" && done > 0 && pauses.get() < 2 {
                            pauses.set(pauses.get() + 1);
                            control.toggle_pause();
                            send.send(done).unwrap();
                        }
                    },
                    Some(&control),
                )
            });

            // Always unblock the worker before joining, including when a check times out.
            let outcome = (|| -> Result<()> {
                let first = receive.recv_timeout(Duration::from_secs(3))?;
                wait_until_paused(&control)?;
                ensure!(receive.recv_timeout(Duration::from_millis(80)).is_err());
                control.toggle_pause();
                let second = receive.recv_timeout(Duration::from_secs(3))?;
                ensure!(second > first, "Compression did not advance after resume");
                wait_until_paused(&control)
            })();
            control.cancel();
            let error = worker
                .join()
                .unwrap()
                .err()
                .expect("freeze should be cancelled");
            outcome.unwrap();
            assert!(error.is::<FreezeCancelled>(), "{error:#}");
        });

        assert_eq!(fs::read(source.join("data")).unwrap(), payload);
        assert!(vault.entries().unwrap().is_empty());
        assert!(!fs::read_dir(&vault.root).unwrap().any(|item| {
            item.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".building-")
        }));
    }

    #[test]
    fn cancellation_before_publish_preserves_source() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("Cancel before publishing");
        fs::create_dir(&source).unwrap();
        let payload = vec![b'X'; 1024 * 1024];
        fs::write(source.join("data"), &payload).unwrap();
        let vault = Vault::open(&fixture.path().join("vault")).unwrap();
        let control = FreezeControl::default();
        let error = vault
            .freeze(
                &source,
                3,
                1,
                &|stage, _, _| {
                    if stage == "Đang kiểm tra thư mục nguồn" {
                        control.cancel();
                    }
                },
                Some(&control),
            )
            .err()
            .expect("freeze should be cancelled before publishing");

        assert!(error.is::<FreezeCancelled>(), "{error:#}");
        assert_eq!(fs::read(source.join("data")).unwrap(), payload);
        assert!(vault.entries().unwrap().is_empty());
    }

    fn wait_until_paused(control: &FreezeControl) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while control.state() != FreezeState::Paused {
            ensure!(Instant::now() < deadline, "Compression did not pause");
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}
