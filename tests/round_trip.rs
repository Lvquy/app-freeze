use serde_json::Value;
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
    process::{Command, Output},
};

fn cli(vault: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_app-freeze"));
    cmd.arg("--vault").arg(vault);
    cmd
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn freeze(vault: &Path, source: &Path) -> String {
    let output = success(
        cli(vault)
            .arg("freeze")
            .arg(source)
            .args(["--yes", "--threads", "1"])
            .output()
            .unwrap(),
    );
    output.split_whitespace().next().unwrap().to_owned()
}

#[test]
fn signed_app_round_trips_with_macos_metadata() {
    signed_round_trip(1);
}

#[test]
fn signed_app_round_trips_in_two_parts() {
    signed_round_trip(2);
}

fn signed_round_trip(parts: usize) {
    let fixture = tempfile::tempdir().unwrap();
    let vault = fixture.path().join("vault");
    let app = fixture.path().join("Bản thử nghiệm.app");
    let contents = app.join("Contents");
    let executable = contents.join("MacOS/Demo");
    let resources = contents.join("Resources");
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    fs::create_dir_all(&resources).unwrap();
    fs::copy("/usr/bin/true", &executable).unwrap();
    fs::write(
        contents.join("Info.plist"),
        br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.appfreeze.roundtrip</string>
<key>CFBundleExecutable</key><string>Demo</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#,
    )
    .unwrap();
    let payload = vec![b'A'; 1024 * 1024];
    let resource = resources.join("payload");
    let link = resources.join("symbolic");
    fs::write(&resource, &payload).unwrap();
    symlink("payload", &link).unwrap();
    success(
        Command::new("/usr/bin/xattr")
            .args(["-w", "com.appfreeze.test", "fixture"])
            .arg(&resource)
            .output()
            .unwrap(),
    );
    success(
        Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&app)
            .output()
            .unwrap(),
    );
    let mode = fs::metadata(&executable).unwrap().permissions().mode();

    let id = if parts == 1 {
        freeze(&vault, &app)
    } else {
        success(
            cli(&vault)
                .arg("freeze")
                .arg(&app)
                .args(["--yes", "--parts", "2"])
                .output()
                .unwrap(),
        )
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
    };
    assert!(!app.exists());
    let record: Value =
        serde_json::from_slice(&fs::read(vault.join(&id).join("manifest.json")).unwrap()).unwrap();
    assert_eq!(record["signed"], true);
    if parts == 2 {
        assert!(vault.join(&id).join("part-01.tar.zst").is_file());
        assert!(vault.join(&id).join("part-02.tar.zst").is_file());
    }
    let icon = image::open(vault.join(&id).join("icon.png"))
        .unwrap()
        .into_rgba8();
    assert!(icon.pixels().any(|pixel| pixel.0[3] > 0));
    success(cli(&vault).args(["verify", &id]).output().unwrap());
    success(
        cli(&vault)
            .env("PATH", "/usr/bin:/bin")
            .args(["restore", &id])
            .output()
            .unwrap(),
    );

    assert_eq!(fs::read(&resource).unwrap(), payload);
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("payload"));
    assert_eq!(
        fs::metadata(&executable).unwrap().permissions().mode(),
        mode
    );
    assert_eq!(
        success(
            Command::new("/usr/bin/xattr")
                .args(["-p", "com.appfreeze.test"])
                .arg(&resource)
                .output()
                .unwrap(),
        )
        .trim(),
        "fixture"
    );
    success(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(&app)
            .output()
            .unwrap(),
    );
    assert!(!vault.join(&id).exists());
}

#[test]
fn restore_rejects_conflicts_and_corruption_then_allows_retry() {
    let fixture = tempfile::tempdir().unwrap();
    let vault = fixture.path().join("vault");
    let source = fixture.path().join("Other folder");
    fs::create_dir(&source).unwrap();
    let payload = vec![0u8; 1024 * 1024];
    fs::write(source.join("data"), &payload).unwrap();
    fs::hard_link(source.join("data"), source.join("link")).unwrap();
    let id = freeze(&vault, &source);
    let archive = vault.join(&id).join("app.tar.zst");

    fs::create_dir(&source).unwrap();
    fs::write(source.join("keep"), b"existing").unwrap();
    assert!(
        !cli(&vault)
            .args(["restore", &id])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(source.join("keep")).unwrap(), b"existing");
    fs::remove_dir_all(&source).unwrap();

    let intact = fs::read(&archive).unwrap();
    let mut broken = intact.clone();
    broken[10] ^= 1;
    fs::write(&archive, broken).unwrap();
    assert!(
        !cli(&vault)
            .args(["verify", &id])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !cli(&vault)
            .args(["restore", &id])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!source.exists());

    fs::write(&archive, intact).unwrap();
    success(cli(&vault).args(["restore", &id]).output().unwrap());
    assert_eq!(fs::read(source.join("data")).unwrap(), payload);
    assert_eq!(
        fs::metadata(source.join("data")).unwrap().ino(),
        fs::metadata(source.join("link")).unwrap().ino()
    );
}

#[test]
fn freeze_refuses_running_app_and_keeps_source() {
    let fixture = tempfile::tempdir().unwrap();
    let vault = fixture.path().join("vault");
    let app = fixture.path().join("Busy.app");
    fs::create_dir(&app).unwrap();
    let executable = app.join("keep-running");
    fs::write(&executable, fs::read("/bin/sleep").unwrap()).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    success(
        Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&executable)
            .output()
            .unwrap(),
    );
    let mut process = Command::new(&executable).arg("60").spawn().unwrap();
    let result = cli(&vault).arg("freeze").arg(&app).arg("--yes").output();
    let still_running = process.try_wait().unwrap().is_none();
    let _ = process.kill();
    process.wait().unwrap();
    assert!(still_running, "fixture process stopped before the check");
    let output = result.unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("PID"));
    assert!(executable.exists());
    assert!(success(cli(&vault).arg("list").output().unwrap()).is_empty());
}

#[test]
fn finish_freeze_retries_cleanup_of_the_original() {
    let fixture = tempfile::tempdir().unwrap();
    let vault = fixture.path().join("vault");
    let source = fixture.path().join("Interrupted");
    fs::create_dir(&source).unwrap();
    let payload = vec![b'Z'; 1024 * 1024];
    let locked = source.join("locked");
    fs::write(&locked, &payload).unwrap();
    change_flags("uchg", &locked);
    let id = freeze(&vault, &source);
    let pending = source.with_file_name(format!(".appfreeze-{id}.pending"));
    assert!(!source.exists());
    assert!(pending.join("locked").exists());

    change_flags("nouchg", &pending.join("locked"));
    success(cli(&vault).args(["finish-freeze", &id]).output().unwrap());
    assert!(!pending.exists());
    success(cli(&vault).args(["restore", &id]).output().unwrap());
    change_flags("nouchg", &locked);
    assert_eq!(fs::read(locked).unwrap(), payload);
}

fn change_flags(flags: &str, path: &Path) {
    success(
        Command::new("/usr/bin/chflags")
            .arg(flags)
            .arg(path)
            .output()
            .unwrap(),
    );
}
