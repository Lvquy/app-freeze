use anyhow::{Context, Result, bail};
use objc2::{AnyThread, rc::autoreleasepool};
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSWorkspace};
use objc2_foundation::{
    NSByteCountFormatter, NSByteCountFormatterCountStyle, NSDictionary, NSPoint, NSRect, NSSize,
    NSString,
};
use std::{
    ffi::CString,
    fs,
    io::Cursor,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    process::{Command, Stdio},
};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

pub fn format_disk_size(bytes: u64) -> String {
    autoreleasepool(|_| {
        NSByteCountFormatter::stringFromByteCount_countStyle(
            i64::try_from(bytes).unwrap_or(i64::MAX),
            NSByteCountFormatterCountStyle::File,
        )
        .to_string()
    })
}

pub fn disk_usage(path: &Path) -> Option<u64> {
    let output = Command::new("/usr/bin/du")
        .args(["-skx", "--"])
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    // Only the size field is UTF-8; a filesystem path need not be.
    let blocks = output.stdout.split(|byte| *byte == b'\t').next()?;
    std::str::from_utf8(blocks)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

pub fn file_icon(path: &Path) -> Option<image::RgbaImage> {
    let bytes = autoreleasepool(|_| {
        let full_path = NSString::from_str(path.to_str()?);
        let icon = NSWorkspace::sharedWorkspace().iconForFile(&full_path);
        let mut destination = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(96.0, 96.0));
        // The destination lives through the call, and no custom hints are supplied.
        let cg_image =
            unsafe { icon.CGImageForProposedRect_context_hints(&mut destination, None, None) }?;
        let bitmap = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), &cg_image);
        // An empty properties dictionary supplies no format-specific keys or values.
        let png = unsafe {
            bitmap.representationUsingType_properties(
                NSBitmapImageFileType::PNG,
                &NSDictionary::new(),
            )
        }?;
        Some(png.to_vec())
    })?;
    let image = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).ok()?;
    Some(image.thumbnail(96, 96).into_rgba8())
}

pub fn icon_png(path: &Path) -> Option<Vec<u8>> {
    let icon = file_icon(path)?;
    let mut png = Cursor::new(Vec::new());
    icon.write_to(&mut png, image::ImageFormat::Png).ok()?;
    Some(png.into_inner())
}

pub fn ensure_inactive(path: &Path) -> Result<()> {
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_exe(UpdateKind::Always)
            .with_cwd(UpdateKind::Always),
    );
    let is_riot = path.components().any(|component| {
        let name = component.as_os_str().to_string_lossy().to_lowercase();
        name.contains("league of legends")
            || name.contains("riot games")
            || name == "client riot.app"
    });
    for process in system.processes().values() {
        let uses_path = [process.exe(), process.cwd()]
            .into_iter()
            .flatten()
            .any(|used| {
                used.starts_with(path)
                    || used
                        .canonicalize()
                        .is_ok_and(|resolved| resolved.starts_with(path))
            });
        let name = process
            .name()
            .to_string_lossy()
            .to_lowercase()
            .replace([' ', '-', '_'], "");
        let uses_riot = is_riot
            && ["riotclient", "leagueclient", "leagueoflegends", "riotgames"]
                .iter()
                .any(|prefix| name.starts_with(prefix));
        if uses_path || uses_riot {
            bail!(
                "Hãy thoát {} (PID {}) trước khi tiếp tục.",
                process.name().to_string_lossy(),
                process.pid()
            );
        }
    }
    Ok(())
}

pub fn rename_exclusive(from: &Path, to: &Path) -> Result<()> {
    let source = CString::new(from.as_os_str().as_bytes())?;
    let destination = CString::new(to.as_os_str().as_bytes())?;
    // Unlike rename(2), this never replaces even an empty directory at the destination.
    if unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("Không thể chuyển {} sang {}", from.display(), to.display()));
    }
    Ok(())
}

pub fn verifies_signature(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "app")
        && Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
}

pub fn same_volume(a: &Path, b: &Path) -> Result<bool> {
    Ok(fs::metadata(a)?.dev() == fs::metadata(b)?.dev())
}

pub fn launch(path: &Path) -> Result<()> {
    if !Command::new("/usr/bin/open").arg(path).status()?.success() {
        bail!("Đã khôi phục nhưng không mở được {}", path.display());
    }
    Ok(())
}
