mod freeze_control;
mod gui;
mod inventory;
mod macos;
mod vault;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};
use vault::Vault;

#[derive(Parser)]
#[command(version, about = "Nén và khôi phục ứng dụng macOS bằng Zstandard")]
struct Cli {
    /// Kho lưu trữ. Mặc định là ~/Library/Application Support/AppFreeze/Vault
    #[arg(long, global = true)]
    vault: Option<PathBuf>,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Mở giao diện desktop
    Gui,
    /// Liệt kê ứng dụng trong /Applications và ~/Applications
    Scan,
    /// Lấy mẫu để ước tính dung lượng sau nén
    Analyze {
        path: PathBuf,
        #[arg(long, value_enum, default_value_t = Level::Balanced)]
        level: Level,
    },
    /// Tạo bản lưu đã xác minh và dọn thư mục gốc
    Freeze {
        path: PathBuf,
        /// Xác nhận dọn thư mục gốc sau khi bản lưu được xác minh
        #[arg(long, required = true)]
        yes: bool,
        #[arg(long, value_enum, default_value_t = Level::Balanced)]
        level: Level,
        /// Số luồng nén Zstandard
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=16))]
        threads: Option<u32>,
    },
    /// Liệt kê các bản lưu trong kho
    List,
    /// Kiểm tra checksum BLAKE3 và luồng giải nén
    Verify { id: String },
    /// Tiếp tục dọn bản gốc tạm sau khi tác vụ đóng băng bị gián đoạn
    FinishFreeze { id: String },
    /// Khôi phục về vị trí cũ
    Restore {
        id: String,
        /// Mở gói .app sau khi khôi phục
        #[arg(long)]
        launch: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Level {
    Fast,
    Balanced,
    High,
    Maximum,
}

impl Level {
    const ALL: [Self; 4] = [Self::Fast, Self::Balanced, Self::High, Self::Maximum];

    fn value(self) -> i32 {
        match self {
            Self::Fast => 3,
            Self::Balanced => 6,
            Self::High => 12,
            Self::Maximum => 19,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Fast => "Nhanh",
            Self::Balanced => "Cân bằng",
            Self::High => "Cao",
            Self::Maximum => "Tối đa",
        }
    }
}

fn main() -> ExitCode {
    if let Err(error) = run() {
        eprintln!("{error:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let vault_path = match cli.vault {
        Some(path) => path,
        None => home()?.join("Library/Application Support/AppFreeze/Vault"),
    };
    let last = std::cell::RefCell::new(String::new());
    let progress = |stage: &str, _done: u64, _total: u64| {
        if *last.borrow() != stage {
            eprintln!("{stage}…");
            stage.clone_into(&mut last.borrow_mut());
        }
    };
    match cli.action.unwrap_or(Action::Gui) {
        Action::Gui => gui::run(vault_path),
        Action::Scan => {
            for app in applications() {
                println!("{}", app.display());
            }
            Ok(())
        }
        Action::Analyze { path, level } => {
            let path = vault::checked_source(&path)?;
            let estimate = inventory::Inventory::scan(&path)?.estimate(level.value())?;
            println!("{}", estimate_text(&estimate));
            Ok(())
        }
        Action::Freeze {
            path,
            yes: _,
            level,
            threads,
        } => {
            let (entry, warning) = Vault::open(&vault_path)?.freeze(
                &path,
                level.value(),
                threads.unwrap_or_else(default_threads),
                &progress,
                None,
            )?;
            println!(
                "{}  {} → {}  {}",
                entry.id,
                size(entry.logical),
                size(entry.packed),
                entry.original.display()
            );
            println!(
                "Ước tính giải phóng {} trên ổ nguồn.",
                size(entry.estimated_saved)
            );
            if let Some(warning) = warning {
                eprintln!("{warning}");
            }
            Ok(())
        }
        Action::List => {
            for entry in Vault::open(&vault_path)?.entries()? {
                println!(
                    "{}  {}  {}",
                    entry.id,
                    size(entry.packed),
                    entry.original.display()
                );
            }
            Ok(())
        }
        Action::Verify { id } => {
            Vault::open(&vault_path)?.verify(&id, &progress)?;
            println!("Bản lưu {id} hợp lệ.");
            Ok(())
        }
        Action::FinishFreeze { id } => {
            let entry = Vault::open(&vault_path)?.finish_freeze(&id, &progress)?;
            println!("Đã hoàn tất đóng băng {}", entry.original.display());
            Ok(())
        }
        Action::Restore { id, launch } => {
            let (entry, warning) = Vault::open(&vault_path)?.restore(&id, launch, &progress)?;
            println!("Đã khôi phục {}", entry.original.display());
            if let Some(warning) = warning {
                eprintln!("{warning}");
            }
            Ok(())
        }
    }
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("Không tìm thấy thư mục tài khoản.")
}

fn applications() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Ok(home) = home() {
        roots.push(home.join("Applications"));
    }
    let mut apps = Vec::new();
    for root in roots {
        for item in walkdir::WalkDir::new(root)
            .min_depth(1)
            .max_depth(3)
            .into_iter()
            .filter_entry(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .flatten()
        {
            if item.file_type().is_dir()
                && vault::is_app(item.path())
                && !item.path().ancestors().skip(1).any(vault::is_app)
            {
                apps.push(item.into_path());
            }
        }
    }
    apps.sort_by_key(|path| title(path).to_lowercase());
    apps.dedup();
    apps
}

fn title(path: &Path) -> String {
    if vault::is_app(path) {
        path.file_stem()
    } else {
        path.file_name()
    }
    .unwrap_or(path.as_os_str())
    .to_string_lossy()
    .into_owned()
}

fn size(bytes: u64) -> String {
    macos::format_disk_size(bytes)
}

fn default_threads() -> u32 {
    std::thread::available_parallelism().map_or(1, |count| count.get().min(4) as u32)
}

fn estimate_text(estimate: &inventory::Estimate) -> String {
    format!(
        "Dữ liệu {} · Dung lượng trên ổ {} · Bản nén ước tính {} · Đã đọc {}",
        size(estimate.logical),
        size(estimate.allocated),
        size(estimate.packed),
        size(estimate.sampled)
    )
}
