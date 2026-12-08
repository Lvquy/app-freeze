use crate::{
    Level, applications, default_threads, estimate_text,
    freeze_control::{FreezeCancelled, FreezeControl, FreezeState},
    inventory::Inventory,
    macos, size, title,
    vault::{Entry, ICON, Vault, checked_source, is_app},
};
use anyhow::{Context, Result};
use eframe::egui::{
    self, Align, Button, Color32, Context as UiContext, Frame, Layout, RichText, Stroke,
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
};

const BG: Color32 = Color32::from_rgb(15, 21, 30);
const PANEL: Color32 = Color32::from_rgb(25, 34, 47);
const EDGE: Color32 = Color32::from_rgb(46, 60, 78);
const TEXT: Color32 = Color32::from_rgb(234, 242, 249);
const MUTED: Color32 = Color32::from_rgb(159, 177, 197);
const ACCENT: Color32 = Color32::from_rgb(143, 224, 205);
const ERROR: Color32 = Color32::from_rgb(255, 167, 150);

pub fn run(vault: PathBuf) -> Result<()> {
    let icon =
        image::load_from_memory_with_format(include_bytes!("../icon.png"), image::ImageFormat::Png)
            .context("Không đọc được icon.png của AppFreeze.")?
            .thumbnail(512, 512)
            .into_rgba8();
    let dock_icon = egui::IconData {
        width: icon.width(),
        height: icon.height(),
        rgba: icon.into_raw(),
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1060.0, 720.0])
            .with_min_inner_size([890.0, 570.0])
            .with_title("AppFreeze")
            .with_icon(dock_icon),
        ..Default::default()
    };
    eframe::run_native(
        "AppFreeze",
        options,
        Box::new(move |cc| {
            configure(&cc.egui_ctx);
            Ok(Box::new(App::new(vault, &cc.egui_ctx)))
        }),
    )
    .map_err(|err| anyhow::anyhow!("Không mở được giao diện: {err}"))
}

#[derive(Default)]
struct ProgressState {
    stage: String,
    done: u64,
    total: u64,
}

struct Job {
    progress: Arc<Mutex<ProgressState>>,
    result: mpsc::Receiver<Result<String>>,
    control: Option<Arc<FreezeControl>>,
}

enum Work {
    Analyze(PathBuf),
    Freeze(PathBuf),
    Verify(String),
    FinishFreeze(String),
    Restore(String, bool),
}

#[derive(PartialEq, Eq)]
enum Tab {
    Ready,
    Archived,
}

struct RowDetails {
    bytes: Option<u64>,
    icon: Option<egui::TextureHandle>,
}

type ScannedDetails = (PathBuf, Option<u64>, Option<image::RgbaImage>);

struct App {
    vault: PathBuf,
    apps: Vec<PathBuf>,
    custom: BTreeSet<PathBuf>,
    entries: Vec<Entry>,
    details: BTreeMap<PathBuf, RowDetails>,
    archive_icons: BTreeMap<String, Option<egui::TextureHandle>>,
    details_scan: Option<mpsc::Receiver<ScannedDetails>>,
    filter: String,
    tab: Tab,
    level: Level,
    confirm: Option<PathBuf>,
    job: Option<Job>,
    message: Option<(bool, String)>,
}

impl App {
    fn new(vault: PathBuf, ctx: &UiContext) -> Self {
        let mut app = Self {
            vault,
            apps: Vec::new(),
            custom: BTreeSet::new(),
            entries: Vec::new(),
            details: BTreeMap::new(),
            archive_icons: BTreeMap::new(),
            details_scan: None,
            filter: String::new(),
            tab: Tab::Ready,
            level: Level::Balanced,
            confirm: None,
            job: None,
            message: None,
        };
        app.refresh(ctx, false);
        app
    }

    fn refresh(&mut self, ctx: &UiContext, rescan: bool) {
        let mut apps = applications();
        apps.extend(self.custom.iter().filter(|path| path.is_dir()).cloned());
        apps.sort_by(|a, b| {
            title(a)
                .to_lowercase()
                .cmp(&title(b).to_lowercase())
                .then(a.cmp(b))
        });
        apps.dedup();
        if rescan {
            self.details.clear();
            self.archive_icons.clear();
        }
        if rescan || self.apps != apps {
            self.apps = apps;
            self.scan_details(ctx);
        }
        match Vault::open(&self.vault).and_then(|vault| vault.entries()) {
            Ok(mut entries) => {
                self.archive_icons
                    .retain(|id, _| entries.iter().any(|entry| entry.id == *id));
                entries.sort_by_key(|entry| Reverse(entry.packed));
                self.entries = entries;
            }
            Err(err) => self.message = Some((false, format!("{err:#}"))),
        }
    }

    fn scan_details(&mut self, ctx: &UiContext) {
        self.details.retain(|path, _| self.apps.contains(path));
        let pending: Vec<_> = self
            .apps
            .iter()
            .filter(|path| !self.details.contains_key(*path))
            .cloned()
            .collect();
        let (send, receive) = mpsc::channel();
        self.details_scan = Some(receive);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            for path in pending {
                let icon = macos::file_icon(&path);
                let bytes = macos::disk_usage(&path);
                if send.send((path, bytes, icon)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
    }

    fn poll_details(&mut self, ctx: &UiContext) {
        let Some(scan) = &self.details_scan else {
            return;
        };
        for (path, bytes, icon) in scan.try_iter() {
            let icon = icon.map(|icon| texture(ctx, &path.display().to_string(), icon));
            self.details.insert(path, RowDetails { bytes, icon });
        }
    }

    fn add(&mut self, path: &Path, ctx: &UiContext) {
        match checked_source(path) {
            Ok(path) => {
                self.custom.insert(path.clone());
                self.tab = Tab::Ready;
                self.filter = title(&path);
                self.refresh(ctx, false);
            }
            Err(err) => self.message = Some((false, format!("{err:#}"))),
        }
    }

    fn poll(&mut self, ctx: &UiContext) {
        let Some(job) = &self.job else {
            return;
        };
        let result = match job.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Tác vụ đã dừng đột ngột."))
            }
        };
        self.job = None;
        self.message = Some(match result {
            Ok(message) => (true, message),
            Err(error) if error.is::<FreezeCancelled>() => {
                self.tab = Tab::Ready;
                (true, error.to_string())
            }
            Err(error) => (false, format!("{error:#}")),
        });
        self.refresh(ctx, false);
    }

    fn run(&mut self, work: Work, ctx: &UiContext) {
        if self.job.is_some() {
            return;
        }
        let level = self.level.value();
        let vault = self.vault.clone();
        let ctx = ctx.clone();
        let progress = Arc::new(Mutex::new(ProgressState {
            stage: "Đang chuẩn bị".into(),
            ..Default::default()
        }));
        let (send, receive) = mpsc::channel();
        let state = progress.clone();
        let control = matches!(&work, Work::Freeze(_)).then(|| Arc::new(FreezeControl::default()));
        let worker_control = control.clone();
        std::thread::spawn(move || {
            let update = |stage: &str, done, total| {
                let mut progress = state.lock().unwrap();
                if progress.stage != stage {
                    stage.clone_into(&mut progress.stage);
                }
                progress.done = done;
                progress.total = total;
                ctx.request_repaint();
            };
            let result = do_work(work, &vault, level, &update, worker_control.as_deref());
            let _ = send.send(result);
            ctx.request_repaint();
        });
        self.message = None;
        self.job = Some(Job {
            progress,
            result: receive,
            control,
        });
    }
}

fn do_work(
    work: Work,
    path: &Path,
    level: i32,
    progress: crate::vault::Progress<'_>,
    control: Option<&FreezeControl>,
) -> Result<String> {
    if let Work::Analyze(path) = work {
        progress("Đang lấy mẫu dữ liệu", 0, 0);
        let path = checked_source(&path)?;
        let estimate = Inventory::scan(&path)?.estimate(level)?;
        return Ok(format!("{} · {}", title(&path), estimate_text(&estimate)));
    }
    let vault = Vault::open(path)?;
    match work {
        Work::Freeze(path) => {
            let (entry, warning) =
                vault.freeze(&path, level, default_threads(), progress, control)?;
            Ok(warning.unwrap_or_else(|| {
                format!(
                    "Đã đóng băng {}. Ước tính giải phóng {} trên ổ nguồn.",
                    title(&entry.original),
                    size(entry.estimated_saved)
                )
            }))
        }
        Work::Verify(id) => {
            let entry = vault.verify(&id, progress)?;
            Ok(format!("Bản lưu của {} hợp lệ.", title(&entry.original)))
        }
        Work::FinishFreeze(id) => {
            let entry = vault.finish_freeze(&id, progress)?;
            Ok(format!("Đã hoàn tất đóng băng {}.", title(&entry.original)))
        }
        Work::Restore(id, launch) => {
            let (entry, warning) = vault.restore(&id, launch, progress)?;
            Ok(warning.unwrap_or_else(|| format!("Đã khôi phục {}", entry.original.display())))
        }
        Work::Analyze(_) => unreachable!(),
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &UiContext, _frame: &mut eframe::Frame) {
        self.poll_details(ctx);
        self.poll(ctx);
        let idle = self.job.is_none();
        let dropped = ctx.input(|input| input.raw.dropped_files.clone());
        if idle {
            for file in dropped {
                if let Some(path) = file.path {
                    self.add(&path, ctx);
                }
            }
        }

        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG).inner_margin(24))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("AppFreeze").strong().size(32.0).color(TEXT));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_enabled_ui(idle, |ui| {
                            ui.menu_button(RichText::new("+ Thêm mục").color(ACCENT), |ui| {
                                if ui.button("Chọn ứng dụng .app…").clicked() {
                                    ui.close_menu();
                                    if let Some(path) = rfd::FileDialog::new()
                                        .set_directory("/Applications")
                                        .add_filter("Ứng dụng macOS", &["app"])
                                        .pick_file()
                                    {
                                        self.add(&path, ctx);
                                    }
                                }
                                if ui.button("Chọn thư mục…").clicked() {
                                    ui.close_menu();
                                    if let Some(path) = rfd::FileDialog::new().pick_folder() {
                                        self.add(&path, ctx);
                                    }
                                }
                            });
                            if ui.button("Quét lại").clicked() {
                                self.refresh(ctx, true);
                            }
                            if ui
                                .button("Mở kho")
                                .on_hover_text(self.vault.display().to_string())
                                .clicked()
                                && let Err(error) = open_vault(&self.vault)
                            {
                                self.message = Some((false, format!("{error:#}")));
                            }
                        });
                    });
                });
                ui.label(RichText::new("Nén ứng dụng và thư mục trên macOS").color(MUTED));
                ui.add_space(18.0);
                ui.columns(3, |columns| {
                    metric(&mut columns[0], "Sẵn sàng", &self.apps.len().to_string());
                    metric(
                        &mut columns[1],
                        "Đã đóng băng",
                        &self.entries.len().to_string(),
                    );
                    let saved = self
                        .entries
                        .iter()
                        .filter(|entry| !entry.original.exists() && !entry.pending_exists())
                        .fold(0u64, |sum, entry| sum.saturating_add(entry.estimated_saved));
                    metric(&mut columns[2], "Ước tính đã giải phóng", &size(saved));
                });
                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(self.tab == Tab::Ready, "Sẵn sàng")
                        .clicked()
                    {
                        self.tab = Tab::Ready;
                    }
                    if ui
                        .selectable_label(self.tab == Tab::Archived, "Bản lưu")
                        .clicked()
                    {
                        self.tab = Tab::Archived;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_enabled_ui(idle, |ui| {
                            egui::ComboBox::from_id_salt("zstd-level")
                                .selected_text(self.level.label())
                                .show_ui(ui, |ui| {
                                    for level in Level::ALL {
                                        ui.selectable_value(&mut self.level, level, level.label());
                                    }
                                });
                            ui.label(RichText::new("Mức nén").color(MUTED));
                        });
                    });
                });
                let reset_scroll = search_box(ui, &mut self.filter, self.confirm.is_none());
                ui.add_space(12.0);

                if let Some(job) = &self.job {
                    show_progress(ui, job);
                    ui.add_space(8.0);
                }
                if let Some((success, message)) = &self.message {
                    card().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                                if ui.button("×").on_hover_text("Đóng thông báo").clicked() {
                                    ui.data_mut(|data| {
                                        data.insert_temp(egui::Id::new("dismiss"), true)
                                    });
                                }
                                ui.with_layout(Layout::left_to_right(Align::TOP), |ui| {
                                    ui.label(RichText::new(message).color(if *success {
                                        ACCENT
                                    } else {
                                        ERROR
                                    }));
                                });
                            });
                        });
                    });
                    ui.add_space(8.0);
                    if ui
                        .data_mut(|data| data.remove_temp::<bool>(egui::Id::new("dismiss")))
                        .unwrap_or(false)
                    {
                        self.message = None;
                    }
                }

                let query = self.filter.trim().to_lowercase();
                let matches = |path: &Path| path.to_string_lossy().to_lowercase().contains(&query);
                let mut work = None;
                let mut confirm = None;
                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt(match self.tab { Tab::Ready => "ready", Tab::Archived => "archived" })
                    .auto_shrink([false, false]);
                if reset_scroll {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                scroll
                    .show(ui, |ui| {
                        let mut count = 0;
                        match self.tab {
                            Tab::Ready => {
                                let mut apps: Vec<_> = self.apps.iter().filter(|path| matches(path)).collect();
                                apps.sort_by_key(|path| Reverse(self.details.get(*path).and_then(|details| details.bytes)));
                                for path in apps {
                                    count += 1;
                                    let details = self.details.get(path);
                                    let icon = details.and_then(|details| details.icon.as_ref());
                                    let used = match details {
                                        Some(details) => details.bytes.map_or_else(
                                            || "Không đọc được".to_owned(),
                                            size,
                                        ),
                                        None => "Đang đo…".to_owned(),
                                    };
                                    ui.push_id(path, |ui| row(ui, path, icon, None, &[(&used, "Toàn bộ trên ổ")], |ui| {
                                        if ui.add_enabled(idle, action("Đóng băng")).clicked() {
                                            confirm = Some(path.clone());
                                        }
                                        if ui.add_enabled(idle, Button::new("Phân tích")).clicked()
                                        {
                                            work = Some(Work::Analyze(path.clone()));
                                        }
                                    }));
                                }
                            }
                            Tab::Archived => {
                                for entry in
                                    self.entries.iter().filter(|entry| matches(&entry.original))
                                {
                                    count += 1;
                                    let occupied = entry.original.exists();
                                    let pending = entry.pending_exists();
                                    let status = if occupied {
                                        format!(
                                            "Đường dẫn gốc đang có dữ liệu · {}",
                                            entry.id
                                        )
                                    } else if pending {
                                        format!("{} · Còn bản gốc tạm", entry.id)
                                    } else {
                                        entry.id.clone()
                                    };
                                    let icon = self.archive_icons.entry(entry.id.clone()).or_insert_with(|| {
                                        let bytes = std::fs::read(self.vault.join(&entry.id).join(ICON)).ok()?;
                                        let icon = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).ok()?;
                                        Some(texture(ctx, &entry.id, icon.thumbnail(96, 96).into_rgba8()))
                                    });
                                    let before = size(entry.allocated);
                                    let after = size(entry.packed);
                                    row(ui, &entry.original, icon.as_ref(), Some(&status), &[
                                        (&before, "Trước khi nén"),
                                        (&after, "Sau khi nén"),
                                    ], |ui| {
                                        if entry.is_app()
                                            && ui
                                                .add_enabled(
                                                    idle && !occupied,
                                                    action("Khôi phục & mở"),
                                                )
                                                .clicked()
                                        {
                                            work = Some(Work::Restore(entry.id.clone(), true));
                                        }
                                        if ui
                                            .add_enabled(
                                                idle && !occupied,
                                                Button::new("Khôi phục"),
                                            )
                                            .clicked()
                                        {
                                            work = Some(Work::Restore(entry.id.clone(), false));
                                        }
                                        if pending && !occupied {
                                            if ui
                                                .add_enabled(idle, Button::new("Dọn bản gốc tạm"))
                                                .on_hover_text("Kiểm tra bản lưu rồi tiếp tục tác vụ đóng băng.")
                                                .clicked()
                                            {
                                                work = Some(Work::FinishFreeze(entry.id.clone()));
                                            }
                                        } else if ui.add_enabled(idle, Button::new("Kiểm tra")).clicked()
                                        {
                                            work = Some(Work::Verify(entry.id.clone()));
                                        }
                                    });
                                }
                            }
                        }
                        if count == 0 {
                            let empty = if !query.is_empty() {
                                "Không tìm thấy mục phù hợp."
                            } else if self.tab == Tab::Archived {
                                "Các mục đã đóng băng sẽ xuất hiện tại đây."
                            } else {
                                "Chọn ứng dụng hoặc thư mục để bắt đầu."
                            };
                            ui.label(RichText::new(empty).color(MUTED));
                        }
                    });
                if let Some(work) = work {
                    self.run(work, ctx);
                }
                if confirm.is_some() {
                    self.confirm = confirm;
                }
            });

        if let Some(path) = self.confirm.clone() {
            let modal = egui::Modal::new(egui::Id::new("confirm-freeze")).show(ctx, |ui| {
                ui.set_max_width(450.0);
                ui.heading(format!("Đóng băng {}?", title(&path)));
                ui.label(RichText::new(path.display().to_string()).color(MUTED));
                ui.add_space(8.0);
                ui.label("AppFreeze sẽ dọn thư mục gốc sau khi kiểm tra bản lưu. Hãy thoát ứng dụng và trình cập nhật trước khi tiếp tục.");
                ui.add_space(8.0);
                ui.horizontal(|ui| (ui.button("Huỷ").clicked(), ui.add(action("Đóng băng")).clicked())).inner
            });
            let (cancel, freeze) = modal.inner;
            if cancel || freeze || modal.should_close() {
                self.confirm = None;
            }
            if freeze {
                self.run(Work::Freeze(path), ctx);
                self.tab = Tab::Archived;
                self.filter.clear();
            }
        }
    }
}

fn configure(ctx: &UiContext) {
    let mut fonts = egui::FontDefinitions::default();
    if let Ok(data) = std::fs::read("/System/Library/Fonts/Supplemental/Arial.ttf") {
        let name = "Arial".to_owned();
        fonts
            .font_data
            .insert(name.clone(), Arc::new(egui::FontData::from_owned(data)));
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, name);
    }
    ctx.set_fonts(fonts);
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(9.0, 8.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    style.visuals = egui::Visuals::dark();
    style.visuals.override_text_color = Some(TEXT);
    style.visuals.panel_fill = BG;
    style.visuals.window_fill = PANEL;
    style.visuals.extreme_bg_color = PANEL;
    style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(36, 48, 65);
    style.visuals.selection.bg_fill = Color32::from_rgb(39, 84, 79);
    for (kind, size) in [
        (egui::TextStyle::Body, 15.0),
        (egui::TextStyle::Button, 14.0),
    ] {
        style
            .text_styles
            .insert(kind, egui::FontId::proportional(size));
    }
    ctx.set_style(style);
}

fn card() -> Frame {
    Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0_f32, EDGE))
        .corner_radius(9)
        .inner_margin(13)
}

fn metric(ui: &mut egui::Ui, label: &str, value: &str) {
    card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(RichText::new(label).size(14.0).color(MUTED));
        ui.label(RichText::new(value).size(25.0).strong().color(ACCENT));
    });
}

fn action(label: &str) -> Button<'_> {
    Button::new(RichText::new(label).color(BG).strong()).fill(ACCENT)
}

fn show_progress(ui: &mut egui::Ui, job: &Job) {
    let (stage, done, total) = {
        let progress = job.progress.lock().unwrap();
        (progress.stage.clone(), progress.done, progress.total)
    };
    let state = job.control.as_ref().map(|control| control.state());
    let label = match state {
        Some(FreezeState::Pausing) => "Đang tạm dừng…",
        Some(FreezeState::Paused) => "Đã tạm dừng",
        Some(FreezeState::Cancelling) => "Đang hủy nén…",
        _ => &stage,
    };
    let text = if done > 0 {
        format!("{label} · {}", size(done))
    } else {
        label.to_owned()
    };
    ui.horizontal(|ui| {
        if state != Some(FreezeState::Paused) {
            ui.spinner();
        }
        ui.label(text);
        if let Some(control) = &job.control {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let enabled = matches!(
                    state,
                    Some(FreezeState::Running | FreezeState::Pausing | FreezeState::Paused)
                );
                if ui
                    .add_enabled(enabled, Button::new(RichText::new("Hủy nén").color(ERROR)))
                    .clicked()
                {
                    control.cancel();
                    ui.ctx().request_repaint();
                }
                let pause = if state == Some(FreezeState::Running) {
                    "Tạm dừng"
                } else {
                    "Tiếp tục"
                };
                if ui.add_enabled(enabled, Button::new(pause)).clicked() {
                    control.toggle_pause();
                    ui.ctx().request_repaint();
                }
            });
        }
    });
    if total > 0 {
        let fraction = (done as f64 / total as f64).min(1.0) as f32;
        ui.add(egui::ProgressBar::new(fraction).fill(ACCENT));
    }
}

fn search_box(ui: &mut egui::Ui, query: &mut String, shortcuts: bool) -> bool {
    let focus = shortcuts
        && ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::F));
    let mut changed = false;
    Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0_f32, EDGE))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.set_min_width(ui.available_width());
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(17.0, 20.0), egui::Sense::hover());
                let center = rect.center() - egui::vec2(1.0, 1.0);
                let stroke = Stroke::new(1.5_f32, ACCENT);
                ui.painter().circle_stroke(center, 4.5, stroke);
                ui.painter().line_segment(
                    [center + egui::vec2(3.4, 3.4), center + egui::vec2(7.0, 7.0)],
                    stroke,
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let clear = if query.is_empty() {
                        ui.label(RichText::new("⌘F").color(MUTED));
                        false
                    } else {
                        ui.add(Button::new("×").frame(false))
                            .on_hover_text("Xóa tìm kiếm")
                            .clicked()
                    };
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let response = ui.add(
                            egui::TextEdit::singleline(query)
                                .id_salt("app-search")
                                .hint_text("Tìm kiếm theo tên hoặc đường dẫn")
                                .desired_width(f32::INFINITY)
                                .min_size(egui::vec2(0.0, 27.0))
                                .frame(false),
                        );
                        let escape = response.has_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Escape));
                        if clear || escape {
                            changed = !query.is_empty();
                            query.clear();
                        } else {
                            changed = response.changed();
                        }
                        if focus || clear {
                            response.request_focus();
                        }
                    });
                });
            });
        });
    changed
}

fn texture(ctx: &UiContext, name: &str, icon: image::RgbaImage) -> egui::TextureHandle {
    let dimensions = [icon.width() as usize, icon.height() as usize];
    let image = egui::ColorImage::from_rgba_unmultiplied(dimensions, icon.as_raw());
    ctx.load_texture(name, image, egui::TextureOptions::LINEAR)
}

fn row(
    ui: &mut egui::Ui,
    path: &Path,
    icon: Option<&egui::TextureHandle>,
    status: Option<&str>,
    storage_values: &[(&str, &str)],
    controls: impl FnOnce(&mut egui::Ui),
) {
    card().show(ui, |ui| {
        ui.horizontal(|ui| {
            let icon_size = egui::vec2(42.0, 42.0);
            if let Some(icon) = icon {
                ui.add(egui::Image::new((icon.id(), icon_size)));
            } else {
                let (rect, _) = ui.allocate_exact_size(icon_size, egui::Sense::hover());
                ui.painter()
                    .rect_filled(rect, 8.0, Color32::from_rgb(35, 57, 65));
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    if is_app(path) { "APP" } else { "DIR" },
                    egui::FontId::proportional(12.0),
                    ACCENT,
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                controls(ui);
                for &(value, label) in storage_values.iter().rev() {
                    let storage = ui.allocate_ui_with_layout(
                        egui::vec2(110.0, 34.0),
                        Layout::top_down(Align::RIGHT),
                        |ui| {
                            ui.set_min_width(110.0);
                            ui.spacing_mut().item_spacing.y = 3.0;
                            ui.label(RichText::new(value).strong().color(ACCENT));
                            ui.label(RichText::new(label).size(12.0).color(MUTED));
                        },
                    );
                    if status.is_none() {
                        storage.response.on_hover_text("Dung lượng trên ổ của toàn bộ mục đã chọn, kể cả các phiên bản cũ còn bên trong gói ứng dụng.");
                    }
                }
                ui.add_space(12.0);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.vertical(|ui| {
                        ui.add(
                            egui::Label::new(RichText::new(title(path)).size(16.0).strong())
                                .truncate(),
                        )
                        .on_hover_text(path.display().to_string());
                        let path_label = path.display().to_string();
                        ui.add(
                            egui::Label::new(
                                RichText::new(status.unwrap_or(&path_label))
                                    .size(13.0)
                                    .color(MUTED),
                            )
                            .truncate(),
                        )
                        .on_hover_text(path_label);
                    });
                });
            });
        });
    });
}

fn open_vault(path: &Path) -> Result<()> {
    Vault::open(path)?;
    let status = std::process::Command::new("/usr/bin/open")
        .arg(path.canonicalize()?)
        .status()?;
    status
        .success()
        .then_some(())
        .context("Không mở được kho trong Finder.")
}
