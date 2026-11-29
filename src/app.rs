//! Native window: path, background scan, size columns, and treemap.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use eframe::egui::{
    self, Align2, Color32, FontId, Key, Label, Mesh, Pos2, ScrollArea, Sense, Stroke, TextEdit,
};
use egui_extras::{Column, TableBuilder};

use crate::finder::reveal_in_finder;
use crate::scan::{scan_with_volume, volume_space, VolumeSpace};
use crate::{
    ext_color, ext_description, ext_label, format_bytes, format_scan_share, layout_node, legend_of,
    mounted_volumes, scan_note, share_px, sort_tree, BlobNote, DiskAccess, LegendRow,
    MountedVolume, Node, PxRect, ScanResult, SortColumn, Tiling, VolumeKind, HIDDEN_KEY,
    HIDDEN_NAME,
};

pub const APP_TITLE: &str = "SpaceTree";

/// Shown when Scan or Enter submits a path field with no text.
const EMPTY_PATH_ERROR: &str = "path is empty";

enum Phase {
    Idle,
    Scanning(PathBuf),
    Ready,
    Failed(String),
}

struct MapCache {
    focus: PathBuf,
    bounds: PxRect,
    tiling: Tiling,
}

struct FinishedScan {
    result: ScanResult,
    legend: Vec<LegendRow>,
    ollama: BTreeMap<PathBuf, BlobNote>,
    sort: SortColumn,
    descending: bool,
}

enum ScanUpdate {
    Volume(VolumeSpace),
    Finished(Result<FinishedScan, String>),
}

struct SpaceTreeApp {
    path_text: String,
    chosen_path: Option<PathBuf>,
    phase: Phase,
    result: Option<ScanResult>,
    rx: Option<Receiver<ScanUpdate>>,
    volume: VolumeSpace,
    expanded: HashSet<PathBuf>,
    sort: SortColumn,
    descending: bool,
    autoscan: bool,
    selected: Option<PathBuf>,
    path_focused: bool,
    /// Set when an empty path is submitted while a scan is on screen.
    /// Cleared when the field changes or a scan actually starts.
    input_error: Option<String>,
    last_note: Option<String>,
    split_top: f32,
    legend: Vec<LegendRow>,
    /// Which Ollama model each blob file in the scan belongs to.
    ollama: BTreeMap<PathBuf, BlobNote>,
    /// Symlink targets of rows the table has drawn, read once per scan
    /// instead of once per frame.
    links: RefCell<HashMap<PathBuf, Option<PathBuf>>>,
    map_cache: Option<MapCache>,
    zoom: Option<PathBuf>,
    /// Extension key under the pointer in the legend; the map dims the rest.
    legend_hover: Option<String>,
    /// What this scan's `Hidden space` row holds, written once per scan.
    hidden_help: String,
    /// Mounted volumes, read when the Volumes menu opens.
    volumes: Option<Vec<MountedVolume>>,
}

impl SpaceTreeApp {
    fn new() -> Self {
        let autoscan = std::env::var_os("SPACETREE_AUTOSCAN").map(PathBuf::from);
        Self {
            path_text: autoscan
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(default_path),
            chosen_path: autoscan.clone(),
            phase: Phase::Idle,
            result: None,
            rx: None,
            volume: VolumeSpace::default(),
            expanded: HashSet::new(),
            sort: SortColumn::Size,
            descending: true,
            autoscan: autoscan.is_some(),
            selected: None,
            path_focused: false,
            input_error: None,
            last_note: None,
            split_top: 0.42,
            legend: Vec::new(),
            ollama: BTreeMap::new(),
            links: RefCell::new(HashMap::new()),
            map_cache: None,
            zoom: None,
            legend_hover: None,
            hidden_help: String::new(),
            volumes: None,
        }
    }

    /// `Some(path)` when a worker should walk that path.
    ///
    /// An empty field is input validation. A scan already on screen stays
    /// there, including its selection and volume figures, so a stray submit
    /// cannot discard it. With nothing loaded, the window shows the failure.
    fn prepare_scan(&mut self) -> Option<PathBuf> {
        if matches!(self.phase, Phase::Scanning(_)) {
            return None;
        }
        if self.path_text.is_empty() {
            self.reject_empty_path();
            return None;
        }
        let path = self
            .chosen_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(&self.path_text));
        self.input_error = None;
        self.phase = Phase::Scanning(path.clone());
        self.clear_loaded();
        Some(path)
    }

    fn reject_empty_path(&mut self) {
        if matches!(self.phase, Phase::Ready) && self.result.is_some() {
            self.input_error = Some(EMPTY_PATH_ERROR.into());
            return;
        }
        self.input_error = None;
        self.phase = Phase::Failed(EMPTY_PATH_ERROR.into());
        self.clear_loaded();
    }

    /// Drop the loaded scan so a hidden selection cannot stay actionable.
    fn clear_loaded(&mut self) {
        self.result = None;
        self.volume = VolumeSpace::default();
        self.selected = None;
        self.last_note = None;
        self.expanded.clear();
        self.legend.clear();
        self.ollama.clear();
        self.links.borrow_mut().clear();
        self.map_cache = None;
        self.zoom = None;
    }

    fn start_scan(&mut self, ctx: &egui::Context) {
        let Some(path) = self.prepare_scan() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let ctx = ctx.clone();
        let sort = self.sort;
        let descending = self.descending;
        thread::Builder::new()
            .name("spacetree-scan".into())
            .spawn(move || {
                // A whole-disk walk can take minutes. Show filesystem free space
                // immediately; it does not depend on the walk's readable total.
                let volume = volume_space(&path);
                let _ = tx.send(ScanUpdate::Volume(volume));
                ctx.request_repaint();
                let msg = match scan_with_volume(&path, volume) {
                    Ok(mut result) => {
                        sort_tree(&mut result.root, sort, descending);
                        let legend = legend_of(&result.root);
                        let ollama = crate::blob_notes(&result.root);
                        Ok(FinishedScan {
                            result,
                            legend,
                            ollama,
                            sort,
                            descending,
                        })
                    }
                    Err(e) => Err(format!("{}: {e}", path.display())),
                };
                let _ = tx.send(ScanUpdate::Finished(msg));
                ctx.request_repaint();
            })
            .expect("scan thread");
    }

    fn poll_scan(&mut self) {
        let Some(rx) = self.rx.take() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(ScanUpdate::Volume(volume)) => self.volume = volume,
                Ok(ScanUpdate::Finished(Ok(mut finished))) => {
                    self.input_error = None;
                    if finished.sort != self.sort || finished.descending != self.descending {
                        sort_tree(&mut finished.result.root, self.sort, self.descending);
                    }
                    self.legend = finished.legend;
                    self.ollama = finished.ollama;
                    self.zoom = None;
                    self.map_cache = None;
                    self.expanded.clear();
                    self.expanded.insert(finished.result.root.path.clone());
                    self.hidden_help = hidden_help(&finished.result);
                    self.result = Some(finished.result);
                    self.phase = Phase::Ready;
                    break;
                }
                Ok(ScanUpdate::Finished(Err(e))) => {
                    self.input_error = None;
                    self.result = None;
                    self.volume = VolumeSpace::default();
                    self.selected = None;
                    self.phase = Phase::Failed(e);
                    break;
                }
                Err(TryRecvError::Empty) => {
                    self.rx = Some(rx);
                    break;
                }
                Err(TryRecvError::Disconnected) => {
                    self.input_error = None;
                    self.result = None;
                    self.volume = VolumeSpace::default();
                    self.selected = None;
                    self.phase = Phase::Failed("scan thread ended unexpectedly".into());
                    break;
                }
            }
        }
    }

    fn note_path_edit(&mut self) {
        self.chosen_path = None;
        self.input_error = None;
    }
}

/// Enter submits the path field. A press while the table or map is focused
/// must not start a scan.
fn enter_submits_path(enter_pressed: bool, path_focused: bool) -> bool {
    enter_pressed && path_focused
}

/// SpaceTree's Dock icon. eframe replaces the bundle icon at runtime with its
/// own default unless the app supplies one.
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/AppIcon.png");

pub fn run() -> eframe::Result<()> {
    let icon = eframe::icon_data::from_png_bytes(APP_ICON_PNG).unwrap_or_default();
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 780.0])
            .with_min_inner_size([800.0, 500.0])
            .with_title(APP_TITLE)
            .with_icon(icon),
        ..Default::default()
    };
    eframe::run_native(
        APP_TITLE,
        opts,
        Box::new(|cc| {
            polish_style(&cc.egui_ctx);
            Ok(Box::new(SpaceTreeApp::new()))
        }),
    )
}

#[cfg(target_os = "macos")]
fn ensure_label_font(ctx: &egui::Context, label: &str) {
    if label.is_ascii() {
        return;
    }
    let attempted = egui::Id::new("system-fallback-font-attempted");
    if ctx.data(|data| data.get_temp::<bool>(attempted).unwrap_or(false))
        || ctx.fonts(|fonts| fonts.has_glyphs(&FontId::proportional(13.0), label))
    {
        return;
    }
    ctx.data_mut(|data| data.insert_temp(attempted, true));
    // Keep a single backing buffer even when egui builds fonts for another display scale.
    static FONT: std::sync::OnceLock<Option<Vec<u8>>> = std::sync::OnceLock::new();
    let Some(bytes) =
        FONT.get_or_init(|| fs::read("/System/Library/Fonts/Supplemental/Arial Unicode.ttf").ok())
    else {
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    let name = "Arial Unicode";
    fonts
        .font_data
        .insert(name.into(), egui::FontData::from_static(bytes).into());
    for family in fonts.families.values_mut() {
        family.push(name.into());
    }
    ctx.set_fonts(fonts);
    ctx.request_repaint();
}

/// Spacing, rounding, and selection color. Layout and information are unchanged.
fn polish_style(ctx: &egui::Context) {
    ctx.style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 5.0);
        style.spacing.button_padding = egui::vec2(9.0, 3.0);
        style.spacing.interact_size.y = 22.0;
        let round = egui::CornerRadius::same(4);
        style.visuals.widgets.inactive.corner_radius = round;
        style.visuals.widgets.hovered.corner_radius = round;
        style.visuals.widgets.active.corner_radius = round;
        style.visuals.selection.bg_fill = Color32::from_rgb(28, 88, 128);
        style.visuals.selection.stroke = Stroke::new(1.0_f32, Color32::from_rgb(190, 225, 245));
    });
}

impl eframe::App for SpaceTreeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.autoscan {
            self.autoscan = false;
            self.start_scan(ctx);
        }
        self.poll_scan();
        #[cfg(target_os = "macos")]
        ensure_label_font(ctx, &self.path_text);

        if ctx.input(|i| i.modifiers.command && i.key_pressed(Key::Q)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if !self.path_focused && matches!(self.phase, Phase::Ready) {
            if ctx.input(|i| i.modifiers.command && i.key_pressed(Key::C)) {
                self.copy_selected(ctx);
            }
            if ctx.input(|i| i.modifiers.command && i.key_pressed(Key::O)) {
                self.reveal_selected();
            }
            if self.zoom.is_some() && ctx.input(|i| i.key_pressed(Key::Escape)) {
                self.zoom_out();
            }
        }
        let submit_path = enter_submits_path(
            ctx.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.command),
            self.path_focused,
        );
        let scanning = matches!(self.phase, Phase::Scanning(_));

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            egui::menu::bar(ui, |ui| {
                ui.menu_button("File", |ui| {
                    let can_use_path =
                        matches!(self.phase, Phase::Ready) && self.selected.is_some();
                    if ui
                        .add_enabled(
                            can_use_path,
                            egui::Button::new("Reveal in Finder").shortcut_text("⌘O"),
                        )
                        .clicked()
                    {
                        self.reveal_selected();
                        ui.close_menu();
                    }
                    if ui
                        .add_enabled(
                            can_use_path,
                            egui::Button::new("Copy Path").shortcut_text("⌘C"),
                        )
                        .clicked()
                    {
                        self.copy_selected(ui.ctx());
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui
                        .add(egui::Button::new("Quit").shortcut_text("⌘Q"))
                        .clicked()
                    {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        ui.close_menu();
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !scanning,
                            egui::Button::new(egui::RichText::new("Scan").strong())
                                .fill(Color32::from_rgb(28, 88, 128)),
                        )
                        .clicked()
                        || submit_path
                    {
                        self.start_scan(ctx);
                    }
                    if ui.button("Browse…").clicked() && !scanning {
                        if let Some(p) = rfd::FileDialog::new().pick_folder() {
                            self.path_text = p.to_string_lossy().into_owned();
                            self.chosen_path = Some(p);
                            self.input_error = None;
                        }
                    }
                    if let Some(path) = ui
                        .add_enabled_ui(!scanning, |ui| self.volumes_menu(ui))
                        .inner
                    {
                        self.path_text = path.to_string_lossy().into_owned();
                        self.chosen_path = Some(path);
                        self.start_scan(ctx);
                    }
                    let edit = ui.add(
                        TextEdit::singleline(&mut self.path_text)
                            .hint_text("Folder to scan")
                            .desired_width(ui.available_width()),
                    );
                    if edit.changed() {
                        self.note_path_edit();
                    }
                    self.path_focused = edit.has_focus();
                });
            });
            if let Some(error) = &self.input_error {
                ui.colored_label(ERROR_FG, error);
            }
        });

        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            if let Some(error) = &self.input_error {
                ui.colored_label(ERROR_FG, error);
            }
            if matches!(self.phase, Phase::Scanning(_) | Phase::Ready)
                && self.volume.root_used.is_some()
                && self.volume.total > 0
            {
                egui::Frame::NONE
                    .fill(Color32::from_rgba_unmultiplied(70, 180, 95, 55))
                    .inner_margin(egui::vec2(5.0, 2.0))
                    .show(ui, |ui| {
                        ui.monospace(volume_summary(
                            self.volume.total,
                            self.volume.free,
                            self.volume.available,
                        ))
                        .on_hover_text("Available at scan start, as System Settings and Finder show it: space nothing occupies plus purgeable space, which stays on disk until macOS clears it to make room (local snapshots, caches, files iCloud also holds).");
                    });
            }
            ui.horizontal(|ui| match &self.phase {
                Phase::Scanning(path) => {
                    ui.add(egui::Spinner::new().size(12.0));
                    ui.label(format!("Scanning… {}", path.display()));
                }
                Phase::Failed(e) => {
                    ui.colored_label(ERROR_FG, e);
                }
                Phase::Ready => {
                    if let Some(result) = &self.result {
                        let walked = result.root.size.saturating_sub(result.hidden);
                        ui.label(format!("in files {}", format_bytes(walked)))
                            .on_hover_text(format!("{walked} bytes found by walking the folders"));
                        if result.hidden > 0 {
                            ui.separator();
                            ui.label(format!("hidden {}", format_bytes(result.hidden)))
                                .on_hover_text(&self.hidden_help);
                        }
                        ui.separator();
                        if let Some(used) = result.volume_used {
                            ui.label(format!("used {}", format_bytes(used)))
                                .on_hover_text(format!(
                                    "{used} bytes used, as System Settings shows it"
                                ));
                            ui.separator();
                            ui.label(format!("capacity {}", format_bytes(result.volume_total)))
                                .on_hover_text(format!("{} bytes", result.volume_total));
                        } else {
                            ui.label(format!("volume {}", format_bytes(result.volume_total)))
                                .on_hover_text(format!("{} bytes", result.volume_total));
                            ui.separator();
                            ui.label(format!(
                                "{} of volume",
                                format_percent(result.root.percent_of_disk)
                            ));
                        }
                        if let Some(sel) = &self.selected {
                            ui.separator();
                            if let Some(node) = find_node(&result.root, sel) {
                                ui.label(format!("selected {}", format_bytes(node.size)))
                                    .on_hover_text(format!("{} bytes", node.size));
                            }
                            ui.label(sel.display().to_string());
                        }
                    }
                }
                Phase::Idle => {
                    ui.label("Ready");
                }
            });
            if matches!(self.phase, Phase::Ready) {
                if let Some(result) = &self.result {
                    if result.error_count > 0 {
                        let (line, act) = incomplete_warning(result);
                        let color = if act {
                            ui.visuals().warn_fg_color
                        } else {
                            ui.visuals().weak_text_color()
                        };
                        let warning = ui.colored_label(color, line);
                        if !result.blocked.is_empty() {
                            warning.on_hover_text(blocked_help(result));
                        }
                    }
                }
            }
            if let Some(note) = &self.last_note {
                ui.separator();
                ui.label(note);
            }
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            if !matches!(self.phase, Phase::Ready) {
                ui.vertical_centered(|ui| {
                    ui.add_space((ui.available_height() * 0.32).max(24.0));
                    match &self.phase {
                        Phase::Scanning(path) => {
                            ui.add(egui::Spinner::new().size(28.0));
                            ui.add_space(8.0);
                            ui.label(egui::RichText::new("Scanning…").size(18.0).strong());
                            ui.label(egui::RichText::new(path.display().to_string()).weak());
                        }
                        Phase::Failed(e) => {
                            ui.label(
                                egui::RichText::new("Scan failed")
                                    .size(18.0)
                                    .strong()
                                    .color(ERROR_FG),
                            );
                            ui.colored_label(ERROR_FG, e);
                        }
                        Phase::Idle => {
                            ui.label(egui::RichText::new("SpaceTree").size(22.0).strong());
                            ui.label(
                                egui::RichText::new(
                                    "See which folders and files hold your disk space.",
                                )
                                .weak(),
                            );
                            ui.add_space(6.0);
                            ui.label(
                                "Enter a folder above and press Scan, or pick a disk or share under Volumes.",
                            );
                        }
                        Phase::Ready => {}
                    }
                });
                return;
            }
            let full_h = ui.available_height().max(1.0);
            let top_h = (full_h * self.split_top).clamp(120.0, (full_h - 90.0).max(120.0));
            let full_w = ui.available_width();
            let legend_w = 180.0_f32.min(full_w * 0.28).max(140.0);
            let gap = 8.0;
            let table_w = (full_w - legend_w - gap).max(200.0);
            let origin = ui.cursor().min;
            let table_rect = egui::Rect::from_min_size(origin, egui::vec2(table_w, top_h));
            let legend_rect = egui::Rect::from_min_size(
                egui::pos2(origin.x + table_w + gap, origin.y),
                egui::vec2(legend_w, top_h),
            );
            ui.allocate_new_ui(egui::UiBuilder::new().max_rect(table_rect), |ui| {
                ui.set_clip_rect(table_rect);
                self.table(ui);
            });
            ui.allocate_new_ui(egui::UiBuilder::new().max_rect(legend_rect), |ui| {
                ui.set_clip_rect(legend_rect);
                self.legend_panel(ui);
            });
            let handle = ui.allocate_response(egui::vec2(ui.available_width(), 6.0), Sense::drag());
            if handle.dragged() {
                self.split_top =
                    (self.split_top + handle.drag_delta().y / full_h).clamp(0.20, 0.80);
            }
            let bar = if handle.hovered() || handle.dragged() {
                ui.visuals().widgets.hovered.bg_fill
            } else {
                ui.visuals().widgets.noninteractive.bg_stroke.color
            };
            ui.painter().rect_filled(handle.rect, 0.0, bar);
            self.treemap(ui);
        });
    }
}

impl SpaceTreeApp {
    /// The Volumes menu: mounted disks and network shares. Returns the one
    /// picked. The list is read when the menu opens, not every frame.
    fn volumes_menu(&mut self, ui: &mut egui::Ui) -> Option<PathBuf> {
        let menu = ui.menu_button("Volumes", |ui| {
            let volumes = self.volumes.get_or_insert_with(mounted_volumes);
            let mut picked = None;
            let mut heading = None;
            for v in volumes.iter() {
                if heading != Some(v.kind) {
                    heading = Some(v.kind);
                    ui.label(
                        egui::RichText::new(match v.kind {
                            VolumeKind::Startup => "Startup disk",
                            VolumeKind::Local => "Other disks",
                            VolumeKind::Network => "Network shares",
                        })
                        .small()
                        .weak(),
                    );
                }
                let text = format!(
                    "{}  ·  {}  ·  {} free",
                    v.name(),
                    v.fs_label(),
                    format_bytes(v.free)
                );
                let hint = format!(
                    "{}\n{}{}",
                    v.path.display(),
                    scan_note(v.kind),
                    if v.read_only { "\nread-only" } else { "" }
                );
                if ui.button(text).on_hover_text(hint).clicked() {
                    picked = Some(v.path.clone());
                }
            }
            if volumes.is_empty() {
                ui.label("No mounted volumes found");
            }
            if picked.is_some() {
                ui.close_menu();
            }
            picked
        });
        if menu.response.clicked() {
            // Read the mount table again the next time the menu draws.
            self.volumes = None;
        }
        menu.inner.flatten()
    }

    /// True when the selection is the synthetic `Hidden space` row.
    fn selected_is_hidden(&self) -> bool {
        let (Some(path), Some(result)) = (&self.selected, &self.result) else {
            return false;
        };
        result.hidden > 0
            && path.parent() == Some(result.root.path.as_path())
            && find_node(&result.root, path).is_some_and(|n| n.color_ext == HIDDEN_KEY)
    }

    fn copy_selected(&mut self, ctx: &egui::Context) {
        if self.selected_is_hidden() {
            self.last_note = Some(format!("{HIDDEN_NAME} has no path to copy"));
            return;
        }
        let Some(path) = &self.selected else {
            return;
        };
        let s = path.display().to_string();
        ctx.copy_text(s.clone());
        self.last_note = Some(format!("copied {s}"));
    }

    fn reveal_selected(&mut self) {
        let Some(path) = &self.selected else {
            return;
        };
        if self.selected_is_hidden() {
            self.last_note = Some(format!(
                "{HIDDEN_NAME} is not a file, so there is nothing to reveal. Hover its row or tile for what it holds."
            ));
            return;
        }
        match reveal_in_finder(path) {
            Ok(()) => self.last_note = Some(format!("revealed {}", path.display())),
            Err(e) => self.last_note = Some(e),
        }
    }

    fn table(&mut self, ui: &mut egui::Ui) {
        let mut toggles = Vec::new();
        let mut new_sort = None;
        let mut clicked: Option<PathBuf> = None;
        let mut dbl: Option<PathBuf> = None;
        let mut ctx_copy: Option<PathBuf> = None;
        let mut ctx_reveal: Option<PathBuf> = None;
        {
            let Some(result) = &self.result else {
                return;
            };
            let ollama = &self.ollama;
            let links = &self.links;
            let mut visible = Vec::new();
            flatten(&result.root, 0, &self.expanded, &mut visible);
            let selected = self.selected.clone();
            let weak = ui.visuals().weak_text_color();
            let root_size = result.root.size;

            let mut header = |ui: &mut egui::Ui, col: SortColumn, label: &str, show_mark: bool| {
                let mark = if show_mark && self.sort == col {
                    if self.descending {
                        " ⏷"
                    } else {
                        " ⏶"
                    }
                } else {
                    ""
                };
                if ui
                    .add(egui::Button::new(
                        egui::RichText::new(format!("{label}{mark}")).strong(),
                    ))
                    .clicked()
                {
                    new_sort = Some(col);
                }
            };

            let pane_h = ui.available_height().max(80.0);
            ScrollArea::horizontal()
                .id_salt("tree-hscroll")
                .auto_shrink([false, false])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .show(ui, |ui| {
                    ui.set_min_width(790.0);
                    ui.set_height(pane_h);
                    TableBuilder::new(ui)
                        .striped(true)
                        .resizable(true)
                        .sense(Sense::click())
                        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                        .min_scrolled_height((pane_h - 28.0).max(80.0))
                        .max_scroll_height(pane_h)
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                        )
                        .column(Column::initial(280.0).at_least(140.0).clip(true))
                        .column(Column::initial(120.0).at_least(72.0).clip(true))
                        .column(Column::initial(84.0).at_least(64.0).clip(true))
                        .column(Column::initial(110.0).at_least(80.0).clip(true))
                        .column(Column::initial(110.0).at_least(80.0).clip(true))
                        .column(Column::initial(72.0).at_least(52.0).clip(true))
                        .header(22.0, |mut row| {
                            row.col(|ui| header(ui, SortColumn::Name, "Name", true));
                            row.col(|ui| header(ui, SortColumn::Size, "Size Proportion", false));
                            row.col(|ui| header(ui, SortColumn::Size, "Percentage", false));
                            row.col(|ui| header(ui, SortColumn::Size, "Physical Size", true));
                            row.col(|ui| header(ui, SortColumn::Logical, "Logical Size", true));
                            row.col(|ui| header(ui, SortColumn::Files, "Files", true));
                        })
                        .body(|body| {
                            body.rows(20.0, visible.len(), |mut row| {
                                let (node, depth) = visible[row.index()];
                                let is_sel = selected.as_ref() == Some(&node.path);
                                row.set_selected(is_sel);
                                let mut path_menu = |ui: &mut egui::Ui| {
                                    if node.color_ext == HIDDEN_KEY {
                                        ui.label(format!(
                                            "{HIDDEN_NAME} is not a file: nothing to reveal or copy"
                                        ));
                                        return;
                                    }
                                    if ui.button("Reveal in Finder").clicked() {
                                        ctx_reveal = Some(node.path.clone());
                                        ui.close_menu();
                                    }
                                    if ui.button("Copy Path").clicked() {
                                        ctx_copy = Some(node.path.clone());
                                        ui.close_menu();
                                    }
                                };
                                row.col(|ui| {
                                    #[cfg(target_os = "macos")]
                                    ensure_label_font(ui.ctx(), &node.name);
                                    ui.add_space(depth as f32 * 14.0);
                                    if node.is_dir {
                                        let open = self.expanded.contains(&node.path);
                                        let tri = if open { "⏷" } else { "⏵" };
                                        if ui.small_button(tri).clicked() {
                                            toggles.push(node.path.clone());
                                        }
                                        let r = ui.add(
                                            Label::new(&node.name).sense(Sense::click()).truncate(),
                                        );
                                        if r.clicked() {
                                            clicked = Some(node.path.clone());
                                        }
                                        if r.double_clicked() {
                                            dbl = Some(node.path.clone());
                                        }
                                        // This label owns its clicks, so the row
                                        // response cannot open the menu for it.
                                        if r.secondary_clicked() {
                                            clicked = Some(node.path.clone());
                                        }
                                        r.context_menu(&mut path_menu);
                                    } else {
                                        ui.add_space(16.0);
                                        let link = links
                                            .borrow_mut()
                                            .entry(node.path.clone())
                                            .or_insert_with(|| fs::read_link(&node.path).ok())
                                            .clone();
                                        match link.ok_or(()) {
                                            Ok(target) => {
                                                ui.colored_label(
                                                    weak,
                                                    format!("{} → {}", node.name, target.display()),
                                                );
                                            }
                                            Err(_) if ollama.contains_key(&node.path) => {
                                                let note = &ollama[&node.path];
                                                #[cfg(target_os = "macos")]
                                                ensure_label_font(ui.ctx(), &note.label);
                                                ui.add(
                                                    Label::new(format!(
                                                        "{}  ·  {}",
                                                        note.label, node.name
                                                    ))
                                                    .truncate(),
                                                )
                                                .on_hover_text(note.detail.join("\n"));
                                            }
                                            Err(_) if node.color_ext == HIDDEN_KEY => {
                                                ui.add(Label::new(&node.name).truncate())
                                                    .on_hover_text(&self.hidden_help);
                                            }
                                            Err(_) => {
                                                ui.add(Label::new(&node.name).truncate());
                                            }
                                        }
                                    }
                                });
                                row.col(|ui| {
                                    proportion_bar(ui, node.size, root_size, &node.color_ext);
                                });
                                row.col(|ui| {
                                    let volume_used = result
                                        .volume_used
                                        .filter(|_| node.path == result.root.path);
                                    if volume_used.is_some() {
                                        ui.painter().rect_filled(
                                            ui.max_rect(),
                                            0.0,
                                            Color32::from_rgba_unmultiplied(70, 180, 95, 55),
                                        );
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if let Some(used) = volume_used {
                                                let percent = used as f64
                                                    / result.volume_total as f64
                                                    * 100.0;
                                                let green = if ui.visuals().dark_mode {
                                                    Color32::from_rgb(110, 220, 135)
                                                } else {
                                                    Color32::from_rgb(20, 110, 45)
                                                };
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "~{percent:.0}% full"
                                                    ))
                                                    .monospace()
                                                    .color(green),
                                                )
                                                .on_hover_text(fullness_help(result, used));
                                            } else {
                                                ui.monospace(format_scan_share(
                                                    node.size, root_size,
                                                ));
                                            }
                                        },
                                    );
                                });
                                row.col(|ui| {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.monospace(format_bytes(node.size))
                                                .on_hover_text(format!("{} bytes", node.size));
                                        },
                                    );
                                });
                                row.col(|ui| {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.monospace(format_bytes(node.logical))
                                                .on_hover_text(format!("{} bytes", node.logical));
                                        },
                                    );
                                });
                                row.col(|ui| {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.monospace(node.files.to_string());
                                        },
                                    );
                                });
                                let r = row.response();
                                if r.clicked() || r.secondary_clicked() {
                                    clicked = Some(node.path.clone());
                                }
                                if r.double_clicked() {
                                    dbl = Some(node.path.clone());
                                }
                                r.context_menu(path_menu);
                            });
                        });
                });
        }

        if let Some(p) = clicked {
            self.selected = Some(p);
        }
        if let Some(p) = dbl {
            let is_dir = self
                .result
                .as_ref()
                .and_then(|result| find_node(&result.root, &p))
                .is_some_and(|node| node.is_dir);
            self.selected = Some(p.clone());
            if is_dir {
                self.zoom = Some(p);
                self.map_cache = None;
            } else {
                self.reveal_selected();
            }
        }
        if let Some(p) = ctx_reveal {
            self.selected = Some(p);
            self.reveal_selected();
        }
        if let Some(p) = ctx_copy {
            self.selected = Some(p);
            self.copy_selected(ui.ctx());
        }
        for p in toggles {
            if !self.expanded.remove(&p) {
                self.expanded.insert(p);
            }
        }
        if let Some(col) = new_sort {
            if self.sort == col {
                self.descending = !self.descending;
            } else {
                self.sort = col;
                self.descending = col != SortColumn::Name;
            }
            if let Some(result) = &mut self.result {
                sort_tree(&mut result.root, self.sort, self.descending);
            }
        }
    }

    fn legend_panel(&mut self, ui: &mut egui::Ui) {
        let root_size = self.result.as_ref().map_or(0, |r| r.root.size);
        let mut hovered = None;
        ui.label(egui::RichText::new("Extension").strong())
            .on_hover_text("Hover a row to highlight its tiles in the map");
        ScrollArea::vertical()
            .id_salt("ext-legend")
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
            .show(ui, |ui| {
                for row in &self.legend {
                    let r = ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let (swatch, _) =
                                ui.allocate_exact_size(egui::vec2(14.0, 14.0), Sense::hover());
                            let rgb = ext_color(&row.key);
                            ui.painter().rect_filled(
                                swatch,
                                3.0,
                                Color32::from_rgb(rgb.r, rgb.g, rgb.b),
                            );
                            ui.add(Label::new(ext_label(&row.key)).truncate());
                        });
                        ui.add(
                            Label::new(
                                egui::RichText::new(format!(
                                    "{}  ·  {}",
                                    format_bytes(row.physical),
                                    format_scan_share(row.physical, root_size)
                                ))
                                .monospace()
                                .small(),
                            )
                            .truncate(),
                        );
                        ui.add(
                            Label::new(egui::RichText::new(ext_description(&row.key)).weak())
                                .truncate(),
                        );
                    });
                    if ui.rect_contains_pointer(r.response.rect) {
                        hovered = Some(row.key.clone());
                        ui.painter().rect_stroke(
                            r.response.rect.expand(2.0),
                            3.0,
                            Stroke::new(1.0_f32, ui.visuals().widgets.hovered.bg_stroke.color),
                            egui::StrokeKind::Outside,
                        );
                    }
                    ui.add_space(4.0);
                }
            });
        self.legend_hover = hovered;
    }

    fn treemap(&mut self, ui: &mut egui::Ui) {
        let Some(result) = &self.result else {
            return;
        };
        let root_size = result.root.size;
        let focus = self.map_focus(&result.root);
        let focus_path = focus.path.clone();
        let focus_size = focus.size;
        let focus_files = focus.files;
        let crumbs = breadcrumbs(&result.root, &focus_path);

        let mut go_to: Option<Option<PathBuf>> = None;
        let header_h = 26.0;
        let (header, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), header_h), Sense::hover());
        ui.allocate_new_ui(
            egui::UiBuilder::new().max_rect(header.shrink2(egui::vec2(4.0, 0.0))),
            |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let zoomed = self.zoom.is_some();
                    if ui
                        .add_enabled(zoomed, egui::Button::new("⬆ Zoom out"))
                        .on_hover_text("Back to the parent folder (Esc)")
                        .clicked()
                    {
                        go_to = Some(None);
                    }
                    ui.separator();
                    let last = crumbs.len().saturating_sub(1);
                    for (i, (path, name)) in crumbs.iter().enumerate() {
                        if i > 0 {
                            ui.label(egui::RichText::new("›").weak());
                        }
                        let text = egui::RichText::new(name);
                        let text = if i == last { text.strong() } else { text };
                        if ui
                            .add(egui::Button::new(text).frame(false))
                            .on_hover_text(path.display().to_string())
                            .clicked()
                            && i != last
                        {
                            go_to = Some(Some(path.clone()));
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "{}  ·  {} of scan  ·  {} files",
                                format_bytes(focus_size),
                                format_scan_share(focus_size, root_size),
                                focus_files
                            ))
                            .monospace()
                            .weak(),
                        );
                    });
                });
            },
        );
        if let Some(target) = go_to {
            match target {
                None => self.zoom_out(),
                Some(path) => {
                    let is_root = self.result.as_ref().is_some_and(|r| r.root.path == path);
                    self.zoom = if is_root { None } else { Some(path) };
                    self.map_cache = None;
                }
            }
            ui.ctx().request_repaint();
            return;
        }

        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click());
        let bounds = px_from_rect(rect);
        let painter = ui.painter().with_clip_rect(rect);
        painter.rect_filled(rect, 0.0, MAP_BG);
        if focus_size == 0 {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "No allocated bytes to draw here",
                FontId::proportional(14.0),
                ui.visuals().weak_text_color(),
            );
            return;
        }
        let stale = self
            .map_cache
            .as_ref()
            .is_none_or(|cache| cache.focus != focus_path || cache.bounds != bounds);
        if stale {
            let tiling = self
                .result
                .as_ref()
                .map(|r| layout_node(self.map_focus(&r.root), bounds));
            if let Some(tiling) = tiling {
                self.map_cache = Some(MapCache {
                    focus: focus_path.clone(),
                    bounds,
                    tiling,
                });
            }
        }
        let Some(cache) = &self.map_cache else {
            return;
        };
        let tiling = &cache.tiling;
        let pointer = response.hover_pos().filter(|p| rect.contains(*p));
        let (px, py) = pointer
            .map(|p| (p.x.floor() as i32, p.y.floor() as i32))
            .unwrap_or((i32::MIN, i32::MIN));
        let hovered_tile = pointer.and_then(|_| tiling.hit_tile(px, py));
        let hovered_top = pointer.and_then(|_| tiling.frames_at(px, py).find(|f| f.depth == 1));
        let selected = self.selected.as_deref();
        let legend_key = self.legend_hover.as_deref();

        // Tiles: allocated-byte area, extension color, soft top-left light.
        for tile in tiling.tiles() {
            let full = screen_rect(tile.rect);
            let paint = if tile.rect.w > 3 && tile.rect.h > 3 {
                full.shrink(0.5)
            } else {
                full
            };
            if tile.merged {
                paint_other(&painter, paint, "Other", tile.weight);
                continue;
            }
            if tile.color_ext == HIDDEN_KEY {
                paint_other(&painter, paint, HIDDEN_NAME, tile.weight);
                continue;
            }
            let rgb = ext_color(&tile.color_ext);
            let mut color = Color32::from_rgb(rgb.r, rgb.g, rgb.b);
            if legend_key.is_some_and(|k| k != tile.color_ext) {
                color = mix(color, MAP_BG, 0.72);
            }
            if paint.width() >= 6.0 && paint.height() >= 6.0 {
                paint_cushion(&painter, paint, color);
            } else if paint.width() > 0.0 && paint.height() > 0.0 {
                painter.rect_filled(paint, 0.0, color);
            }
        }

        // Folder outlines: strong for the focus's children, light for grandchildren.
        for frame in tiling.frames() {
            let r = screen_rect(frame.rect);
            match frame.depth {
                1 => {
                    painter.rect_stroke(
                        r,
                        0.0,
                        Stroke::new(2.0_f32, FRAME_LINE),
                        egui::StrokeKind::Inside,
                    );
                }
                2 => {
                    painter.rect_stroke(
                        r,
                        0.0,
                        Stroke::new(1.0_f32, FRAME_LINE.gamma_multiply(0.55)),
                        egui::StrokeKind::Inside,
                    );
                }
                _ => {}
            }
        }

        // Labels: folder name and size in a pill; large files get name and size.
        let mut pills: Vec<(egui::Rect, &Path)> = Vec::new();
        for frame in tiling.frames().iter().filter(|f| f.depth == 1) {
            if frame.rect.w < 72 || frame.rect.h < 30 {
                continue;
            }
            let r = screen_rect(frame.rect);
            let galley = one_line(
                &painter,
                format!("{}  {}", file_name(&frame.path), format_bytes(frame.weight)),
                FontId::proportional(12.0),
                Color32::WHITE,
                r.width() - 14.0,
            );
            let pill = egui::Rect::from_min_size(
                r.left_top() + egui::vec2(3.0, 3.0),
                galley.size() + egui::vec2(10.0, 4.0),
            );
            let hot = hovered_top.is_some_and(|f| f.path == frame.path);
            painter.rect_filled(pill, 4.0, if hot { PILL_HOT } else { PILL_BG });
            painter.galley(pill.min + egui::vec2(5.0, 2.0), galley, Color32::WHITE);
            pills.push((pill, frame.path.as_path()));
        }
        for tile in tiling.tiles() {
            if tile.merged || tile.color_ext == HIDDEN_KEY || tile.rect.w < 64 || tile.rect.h < 30 {
                continue;
            }
            let r = screen_rect(tile.rect).shrink(5.0);
            let rgb = ext_color(&tile.color_ext);
            let ink = if luminance(rgb.r, rgb.g, rgb.b) > 150.0 {
                Color32::from_rgb(22, 24, 30)
            } else {
                Color32::WHITE
            };
            let name = one_line(
                &painter,
                match self.ollama.get(&tile.path) {
                    Some(note) => note.label.clone(),
                    None => file_name(&tile.path),
                },
                FontId::proportional(12.0),
                ink,
                r.width(),
            );
            let size = (tile.rect.h >= 44).then(|| {
                one_line(
                    &painter,
                    format_bytes(tile.weight),
                    FontId::monospace(11.0),
                    ink.gamma_multiply(0.8),
                    r.width(),
                )
            });
            let block_h = name.size().y + size.as_ref().map_or(0.0, |g| g.size().y);
            let top = egui::pos2(r.left(), r.bottom() - block_h);
            let block = egui::Rect::from_min_size(top, egui::vec2(r.width(), block_h));
            if pills.iter().any(|(p, _)| p.intersects(block)) {
                continue;
            }
            let name_h = name.size().y;
            painter.galley(top, name, ink);
            if let Some(size) = size {
                painter.galley(top + egui::vec2(0.0, name_h), size, ink);
            }
        }

        // Selection and hover outlines on top.
        if let Some(sel) = selected {
            for frame in tiling.frames().iter().filter(|f| f.path == sel) {
                painter.rect_stroke(
                    screen_rect(frame.rect),
                    0.0,
                    Stroke::new(2.5_f32, SELECT),
                    egui::StrokeKind::Inside,
                );
            }
            for tile in tiling.tiles().iter().filter(|t| t.path == sel && !t.merged) {
                let r = screen_rect(tile.rect);
                painter.rect_stroke(
                    r,
                    0.0,
                    Stroke::new(3.0_f32, Color32::from_black_alpha(200)),
                    egui::StrokeKind::Inside,
                );
                painter.rect_stroke(
                    r,
                    0.0,
                    Stroke::new(1.5_f32, SELECT),
                    egui::StrokeKind::Inside,
                );
            }
        }
        if let Some(frame) = hovered_top {
            painter.rect_stroke(
                screen_rect(frame.rect),
                0.0,
                Stroke::new(1.0_f32, Color32::from_white_alpha(90)),
                egui::StrokeKind::Inside,
            );
        }
        if let Some(tile) = hovered_tile {
            painter.rect_stroke(
                screen_rect(tile.rect),
                0.0,
                Stroke::new(1.5_f32, Color32::from_white_alpha(220)),
                egui::StrokeKind::Inside,
            );
        }

        let pill_hit = pointer.and_then(|p| {
            pills
                .iter()
                .find(|(r, _)| r.contains(p))
                .map(|(_, path)| path.to_path_buf())
        });
        let tip = hovered_tile.map(|tile| {
            let mut lines = hover_lines(
                tile,
                pill_hit.as_deref(),
                hovered_top,
                focus_size,
                root_size,
            );
            // The tile itself, not a folder label over it or a merged tail.
            if pill_hit.is_none() && !tile.merged {
                if let Some(note) = self.ollama.get(&tile.path) {
                    lines.extend(note.detail.iter().cloned());
                }
                if tile.color_ext == HIDDEN_KEY {
                    lines.push(self.hidden_help.clone());
                }
            }
            lines
        });
        let target = pill_hit
            .clone()
            .or_else(|| hovered_tile.map(|t| t.path.clone()));
        let target_merged = pill_hit.is_none() && hovered_tile.is_some_and(|t| t.merged);
        let response = match tip {
            Some(lines) => response.on_hover_ui_at_pointer(|ui| {
                ui.set_max_width(360.0);
                for (i, line) in lines.into_iter().enumerate() {
                    if i == 0 {
                        ui.label(egui::RichText::new(line).strong());
                    } else {
                        ui.label(line);
                    }
                }
            }),
            None => response,
        };

        if response.secondary_clicked() {
            self.selected = target.clone().filter(|_| !target_merged);
        }
        if self.selected.is_some() {
            response.context_menu(|ui| {
                if ui.button("Reveal in Finder").clicked() {
                    self.reveal_selected();
                    ui.close_menu();
                }
                if ui.button("Copy Path").clicked() {
                    self.copy_selected(ui.ctx());
                    ui.close_menu();
                }
            });
        }

        if !target_merged && (response.clicked() || response.double_clicked()) {
            if let Some(path) = target {
                let is_dir = self
                    .result
                    .as_ref()
                    .and_then(|result| find_node(&result.root, &path))
                    .is_some_and(|node| node.is_dir);
                if let Some(result) = &self.result {
                    expand_to(&result.root, &path, &mut self.expanded);
                }
                self.selected = Some(path.clone());
                if response.double_clicked() && is_dir {
                    self.zoom = Some(path);
                    self.map_cache = None;
                } else if response.double_clicked() && !is_dir {
                    self.reveal_selected();
                }
            }
        }
    }

    fn map_focus<'a>(&self, root: &'a Node) -> &'a Node {
        let Some(path) = &self.zoom else {
            return root;
        };
        find_node(root, path)
            .filter(|node| node.is_dir)
            .unwrap_or(root)
    }

    fn zoom_out(&mut self) {
        let Some(result) = &self.result else {
            self.zoom = None;
            return;
        };
        let Some(path) = self.zoom.clone() else {
            return;
        };
        let parent = find_with_parent_path(&result.root, &path);
        self.zoom = parent.filter(|p| p != &result.root.path);
        self.map_cache = None;
    }
}

fn flatten<'a>(
    node: &'a Node,
    depth: usize,
    expanded: &HashSet<PathBuf>,
    out: &mut Vec<(&'a Node, usize)>,
) {
    out.push((node, depth));
    if node.is_dir && expanded.contains(&node.path) {
        for child in &node.children {
            flatten(child, depth + 1, expanded, out);
        }
    }
}

fn default_path() -> String {
    std::env::var("HOME").unwrap_or_else(|_| String::from("/"))
}

fn format_percent(p: f64) -> String {
    if !p.is_finite() {
        return "—".into();
    }
    if p == 0.0 {
        "0%".into()
    } else if p.abs() >= 0.0001 {
        format!("{p:.4}%")
    } else {
        format!("{p:.2e}%")
    }
}

fn proportion_bar(ui: &mut egui::Ui, size: u64, root_size: u64, key: &str) {
    let width = ui.available_width().max(4.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 11.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, Color32::from_gray(48));
    let fill_w = share_px(size, root_size, width.floor() as u32) as f32;
    if fill_w > 0.0 {
        let mut fill = rect;
        fill.set_width(fill_w.min(rect.width()));
        let rgb = ext_color(key);
        painter.rect_filled(fill, 3.0, Color32::from_rgb(rgb.r, rgb.g, rgb.b));
    }
}

fn px_from_rect(r: egui::Rect) -> PxRect {
    let x = r.min.x.floor() as i32;
    let y = r.min.y.floor() as i32;
    let x2 = r.max.x.floor() as i32;
    let y2 = r.max.y.floor() as i32;
    PxRect {
        x,
        y,
        w: (x2 - x).max(0) as u32,
        h: (y2 - y).max(0) as u32,
    }
}

fn screen_rect(r: PxRect) -> egui::Rect {
    egui::Rect::from_min_max(
        Pos2::new(r.x as f32, r.y as f32),
        Pos2::new(r.x as f32 + r.w as f32, r.y as f32 + r.h as f32),
    )
}

const MAP_BG: Color32 = Color32::from_rgb(14, 16, 22);
const FRAME_LINE: Color32 = Color32::from_rgb(8, 9, 12);
const PILL_BG: Color32 = Color32::from_rgba_premultiplied(10, 12, 18, 200);
const PILL_HOT: Color32 = Color32::from_rgba_premultiplied(40, 46, 62, 230);
const ERROR_FG: Color32 = Color32::from_rgb(240, 98, 98);
const SELECT: Color32 = Color32::from_rgb(255, 196, 64);

/// Merged small items: slate with a fine hatch so it never reads as a file.
fn paint_other(painter: &egui::Painter, rect: egui::Rect, label: &str, weight: u64) {
    let painter = painter.with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, Color32::from_rgb(52, 56, 66));
    let stroke = Stroke::new(1.0_f32, Color32::from_rgb(78, 84, 98));
    let mut x = rect.left() - rect.height();
    while x < rect.right() {
        painter.line_segment(
            [
                Pos2::new(x, rect.bottom()),
                Pos2::new(x + rect.height(), rect.top()),
            ],
            stroke,
        );
        x += 6.0;
    }
    if rect.width() > 64.0 && rect.height() > 34.0 {
        painter.text(
            rect.center() - egui::vec2(0.0, 7.0),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(12.0),
            Color32::WHITE,
        );
        painter.text(
            rect.center() + egui::vec2(0.0, 8.0),
            Align2::CENTER_CENTER,
            format_bytes(weight),
            FontId::monospace(11.0),
            Color32::from_gray(200),
        );
    } else if rect.width() > 36.0 && rect.height() > 16.0 {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(11.0),
            Color32::WHITE,
        );
    }
}

/// Cushion lit from the top left: bright corner, darker opposite corner.
fn paint_cushion(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.center(), mix(color, Color32::WHITE, 0.16));
    mesh.colored_vertex(rect.left_top(), mix(color, Color32::WHITE, 0.30));
    mesh.colored_vertex(rect.right_top(), color);
    mesh.colored_vertex(rect.right_bottom(), mix(color, Color32::BLACK, 0.30));
    mesh.colored_vertex(rect.left_bottom(), color);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    mesh.add_triangle(0, 3, 4);
    mesh.add_triangle(0, 4, 1);
    painter.add(egui::Shape::mesh(mesh));
}

fn mix(color: Color32, toward: Color32, t: f32) -> Color32 {
    let m = |a: u8, b: u8| -> u8 { (f32::from(a) * (1.0 - t) + f32::from(b) * t).round() as u8 };
    Color32::from_rgb(
        m(color.r(), toward.r()),
        m(color.g(), toward.g()),
        m(color.b(), toward.b()),
    )
}

fn luminance(r: u8, g: u8, b: u8) -> f32 {
    0.299 * f32::from(r) + 0.587 * f32::from(g) + 0.114 * f32::from(b)
}

fn one_line(
    painter: &egui::Painter,
    text: String,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    #[cfg(target_os = "macos")]
    ensure_label_font(painter.ctx(), &text);
    let mut job = egui::text::LayoutJob::simple_singleline(text, font, color);
    job.wrap = egui::text::TextWrapping {
        max_width: max_width.max(1.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    painter.layout_job(job)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Status-bar line for a scan that could not read everything, and whether
/// it asks something of the user: privacy refusals Full Disk Access opens,
/// folders closed by permissions, or failures that are not refusals. Folders
/// only the system reads are expected on every Mac and need nothing.
fn incomplete_warning(result: &ScanResult) -> (String, bool) {
    let plural = |n: u64, one: &str, many: &str| {
        if n == 1 {
            one.to_string()
        } else {
            many.to_string()
        }
    };
    let mut line = format!(
        "Scan incomplete: {} read {}.",
        result.error_count,
        plural(result.error_count, "error", "errors")
    );
    let blocked = result.blocked_count.min(result.error_count);
    let permissions = result.permission_count();
    if blocked > 0 {
        let parts: Vec<String> = [
            (result.unknown_count, "cause unknown"),
            (result.system_count, "system-owned"),
            (result.protected_count, "protected by macOS"),
            (result.privacy_count, "possibly privacy-protected"),
            (permissions, "closed by file permissions"),
        ]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
        line.push_str(&format!(
            " {} {} refused (hover for which): {}.",
            blocked,
            plural(blocked, "folder", "folders"),
            parts.join(", ")
        ));
    }
    let other = result.error_count - blocked;
    if other > 0 && blocked > 0 {
        line.push_str(&format!(
            " {other} other {}.",
            plural(other, "failure", "failures")
        ));
    }
    if result.hidden > 0 {
        line.push_str(" What could not be read is counted in Hidden space.");
    } else if blocked > 0 {
        line.push_str(" Their contents are not counted.");
    } else {
        line.push_str(" Sizes are partial.");
    }
    let act = result.privacy_count > 0 || permissions > 0 || result.unknown_count > 0 || other > 0;
    if result.privacy_count > 0 {
        line.push_str(if result.disk_access == DiskAccess::Denied {
            " Full Disk Access is off for this copy of SpaceTree. If System Settings › Privacy & Security shows it on, remove SpaceTree there and add it again: macOS counts each update as a new app."
        } else {
            " Review permissions for the affected folders."
        });
    } else if !act {
        line.push_str(" These refusals can be expected on this system.");
    }
    (line, act)
}

/// Tooltip of that warning: the folders the system refused to open.
fn blocked_help(result: &ScanResult) -> String {
    let mut lines = vec!["Folders the system refused to open:".to_string()];
    lines.extend(
        result
            .blocked
            .iter()
            .take(24)
            .map(|b| format!("{}  ({})", b.path.display(), b.kind.label())),
    );
    let shown = result.blocked.len().min(24) as u64;
    if result.blocked_count > shown {
        lines.push(format!("and {} more", result.blocked_count - shown));
    }
    lines.join("\n")
}

/// What this scan's `Hidden space` row holds: the part outside the volume,
/// which no permission opens, and the part on it the walk could not read.
fn hidden_help(result: &ScanResult) -> String {
    let mut text = String::from(
        "Space macOS counts as used on this volume that the scan found in no file it could read. With it, the root row equals the used space System Settings shows.",
    );
    if result.hidden_outside > 0 {
        text.push_str(&format!(
            "\n\n{} is outside this volume: the other volumes of its APFS container (VM swap, Preboot, Recovery, Update), less purgeable space. System Settings counts it as used, and no permission lets a scan into it.",
            format_bytes(result.hidden_outside)
        ));
    }
    let inside = result.hidden.saturating_sub(result.hidden_outside);
    if inside > 0 {
        text.push_str(&format!(
            "\n\n{} is on this volume in no file the scan read: folders it could not open, snapshots, and file system metadata.",
            format_bytes(inside)
        ));
        if result.privacy_count > 0 {
            text.push_str(" Full Disk Access may help with privacy-protected folders.");
        } else if result.disk_access == DiskAccess::Granted {
            text.push_str(" Some folders may remain inaccessible with Full Disk Access.");
        }
    }
    text
}

/// The line shown as soon as a whole-volume scan starts: what macOS counts
/// as available, or plain free space when it gives no such figure.
fn volume_summary(total: u64, free: u64, available: Option<u64>) -> String {
    let free = free.min(total);
    let percent = |bytes: u64| bytes as f64 / total as f64 * 100.0;
    match available {
        Some(available) => format!(
            "Whole volume: ~{:.0}% free ({} available of {}, ~{} of it purgeable)",
            percent(available),
            format_bytes(available),
            format_bytes(total),
            format_bytes(available.saturating_sub(free))
        ),
        None => format!(
            "Whole volume: ~{:.0}% free ({} available of {})",
            percent(free),
            format_bytes(free),
            format_bytes(total)
        ),
    }
}

/// Tooltip of the green `~N% full` cell: the figures behind it.
fn fullness_help(result: &ScanResult, used: u64) -> String {
    let mut lines = vec![
        format!(
            "Used: {} of {}, as System Settings shows it",
            format_bytes(used),
            format_bytes(result.volume_total)
        ),
        format!(
            "{} in files read  ·  {} hidden",
            format_bytes(result.root.size.saturating_sub(result.hidden)),
            format_bytes(result.hidden)
        ),
    ];
    match result.volume_available {
        Some(available) => lines.push(format!(
            "Available: {} ({} free now + ~{} purgeable)",
            format_bytes(available),
            format_bytes(result.volume_free),
            format_bytes(available.saturating_sub(result.volume_free))
        )),
        None => lines.push(format!("Free now: {}", format_bytes(result.volume_free))),
    }
    if let Some(on_disk) = result.volume_on_disk.filter(|&bytes| bytes != used) {
        lines.push(format!(
            "On disk: {} for this volume, purgeable space included (what df shows)",
            format_bytes(on_disk)
        ));
    }
    lines.join("\n")
}

/// Tooltip text for the tile under the pointer, or for the folder whose label
/// is under it.
fn hover_lines(
    tile: &crate::Tile,
    pill: Option<&Path>,
    top: Option<&crate::Frame>,
    focus_size: u64,
    root_size: u64,
) -> Vec<String> {
    if let (Some(path), Some(frame)) = (pill, top) {
        if frame.path == path {
            return vec![
                format!("{}/", file_name(path)),
                format!("{}  ·  allocated", format_bytes(frame.weight)),
                format!(
                    "{} of this view  ·  {} of scan",
                    format_scan_share(frame.weight, focus_size),
                    format_scan_share(frame.weight, root_size)
                ),
                "Double-click to zoom in".into(),
            ];
        }
    }
    let mut lines = Vec::new();
    if tile.color_ext == HIDDEN_KEY {
        lines.push(HIDDEN_NAME.into());
        lines.push(format!(
            "{}  ·  used, in no file this scan read",
            format_bytes(tile.weight)
        ));
    } else if tile.merged {
        lines.push("Other: smaller items".into());
        lines.push(format!(
            "{}  ·  allocated, combined",
            format_bytes(tile.weight)
        ));
    } else {
        lines.push(file_name(&tile.path));
        lines.push(format!(
            "{}  ·  {}",
            format_bytes(tile.weight),
            ext_description(&tile.color_ext)
        ));
    }
    lines.push(format!(
        "{} of this view  ·  {} of scan",
        format_scan_share(tile.weight, focus_size),
        format_scan_share(tile.weight, root_size)
    ));
    if let Some(frame) = top {
        lines.push(format!(
            "in {}/  ({})",
            file_name(&frame.path),
            format_bytes(frame.weight)
        ));
    }
    lines
}

/// Root-to-focus path segments for the breadcrumb bar.
fn breadcrumbs(root: &Node, focus: &Path) -> Vec<(PathBuf, String)> {
    let mut out: Vec<(PathBuf, String)> = focus
        .ancestors()
        .take_while(|p| p.starts_with(&root.path) && *p != root.path)
        .map(|p| (p.to_path_buf(), file_name(p)))
        .collect();
    let root_name = if root.name.is_empty() {
        root.path.display().to_string()
    } else {
        root.name.clone()
    };
    out.push((root.path.clone(), root_name));
    out.reverse();
    out
}

fn find_with_parent_path(root: &Node, path: &Path) -> Option<PathBuf> {
    fn walk<'a>(node: &'a Node, parent: Option<&'a Node>, path: &Path) -> Option<&'a Node> {
        if node.path == path {
            return parent;
        }
        if node.is_dir && path.starts_with(&node.path) {
            for child in &node.children {
                if let Some(hit) = walk(child, Some(node), path) {
                    return Some(hit);
                }
            }
        }
        None
    }
    walk(root, None, path).map(|node| node.path.clone())
}

fn find_node<'a>(root: &'a Node, path: &Path) -> Option<&'a Node> {
    if root.path == path {
        return Some(root);
    }
    if root.is_dir && path.starts_with(&root.path) {
        for child in &root.children {
            if let Some(hit) = find_node(child, path) {
                return Some(hit);
            }
        }
    }
    None
}

fn expand_to(root: &Node, path: &Path, expanded: &mut HashSet<PathBuf>) {
    fn walk(node: &Node, path: &Path, expanded: &mut HashSet<PathBuf>) -> bool {
        if node.path == path {
            return true;
        }
        if node.is_dir && path.starts_with(&node.path) {
            for child in &node.children {
                if walk(child, path, expanded) {
                    expanded.insert(node.path.clone());
                    return true;
                }
            }
        }
        false
    }
    walk(root, path, expanded);
}

#[cfg(all(test, target_os = "macos"))]
mod font_tests {
    use super::*;

    #[test]
    fn filename_glyphs_load_the_system_font_only_when_needed() {
        let ctx = egui::Context::default();
        let font = FontId::proportional(13.0);
        let fixture = "模型.txt";
        ctx.begin_pass(Default::default());
        ensure_label_font(&ctx, "report.txt");
        let _ = ctx.end_pass();
        ctx.begin_pass(Default::default());
        assert!(!ctx.fonts(|fonts| fonts.has_glyphs(&font, fixture)));
        ensure_label_font(&ctx, fixture);
        let _ = ctx.end_pass();
        ctx.begin_pass(Default::default());
        assert_eq!(
            ctx.fonts(|fonts| fonts.has_glyphs(&font, fixture)),
            Path::new("/System/Library/Fonts/Supplemental/Arial Unicode.ttf").is_file()
        );
        let _ = ctx.end_pass();
    }
}

#[cfg(test)]
mod scan_state_tests {
    use super::*;

    fn node(path: &str, is_dir: bool, children: Vec<Node>) -> Node {
        Node {
            name: Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string()),
            path: PathBuf::from(path),
            is_dir,
            size: 100,
            logical: 80,
            files: if is_dir { children.len() as u64 } else { 1 },
            color_ext: String::new(),
            modified: None,
            created: None,
            percent_of_disk: 1.0,
            children,
        }
    }

    fn result_with(root: Node) -> ScanResult {
        ScanResult {
            root,
            volume_total: 10_000,
            volume_used: Some(6_000),
            volume_on_disk: Some(5_500),
            volume_free: 4_000,
            volume_available: Some(4_500),
            hidden: 100,
            hidden_outside: 40,
            error_count: 2,
            blocked_count: 1,
            privacy_count: 0,
            unknown_count: 0,
            protected_count: 0,
            system_count: 1,
            blocked: Vec::new(),
            disk_access: DiskAccess::Unknown,
        }
    }

    fn volume_banner() -> VolumeSpace {
        VolumeSpace {
            total: 10_000,
            free: 4_000,
            available: Some(4_500),
            root_used: Some(5_500),
        }
    }

    fn loaded() -> SpaceTreeApp {
        let file = node("/synthetic/notes.txt", false, Vec::new());
        let root = node("/synthetic", true, vec![file]);
        let mut app = SpaceTreeApp::new();
        app.autoscan = false;
        app.path_text = "/synthetic".into();
        app.chosen_path = Some(PathBuf::from("/synthetic"));
        app.phase = Phase::Ready;
        app.result = Some(result_with(root));
        app.selected = Some(PathBuf::from("/synthetic/notes.txt"));
        app.volume = volume_banner();
        app.expanded.insert(PathBuf::from("/synthetic"));
        app.zoom = Some(PathBuf::from("/synthetic"));
        app.last_note = Some("copied /synthetic/notes.txt".into());
        app.hidden_help = "kept help".into();
        app.legend = vec![LegendRow {
            key: "txt".into(),
            physical: 80,
            files: 1,
        }];
        app
    }

    fn assert_loaded_kept(app: &SpaceTreeApp) {
        assert!(matches!(app.phase, Phase::Ready));
        assert_eq!(app.input_error.as_deref(), Some(EMPTY_PATH_ERROR));
        assert_eq!(
            app.selected.as_deref(),
            Some(Path::new("/synthetic/notes.txt"))
        );
        let result = app.result.as_ref().expect("loaded result");
        assert_eq!(result.root.path, Path::new("/synthetic"));
        assert_eq!(result.error_count, 2);
        assert_eq!(result.volume_used, Some(6_000));
        assert_eq!(app.volume.total, 10_000);
        assert_eq!(app.volume.root_used, Some(5_500));
        assert!(app.expanded.contains(Path::new("/synthetic")));
        assert_eq!(app.zoom.as_deref(), Some(Path::new("/synthetic")));
        assert_eq!(app.legend.len(), 1);
        assert_eq!(
            app.last_note.as_deref(),
            Some("copied /synthetic/notes.txt")
        );
        assert_eq!(app.hidden_help, "kept help");
    }

    fn failure(phase: &Phase) -> Option<&str> {
        match phase {
            Phase::Failed(message) => Some(message),
            Phase::Idle | Phase::Scanning(_) | Phase::Ready => None,
        }
    }

    #[test]
    fn empty_path_keeps_the_scan_on_screen() {
        let mut app = loaded();
        app.path_text.clear();
        app.chosen_path = None;
        assert!(app.prepare_scan().is_none());
        assert_loaded_kept(&app);
        assert!(app.prepare_scan().is_none());
        assert_loaded_kept(&app);
    }

    #[test]
    fn editing_the_path_clears_the_validation_error() {
        let mut app = loaded();
        app.path_text.clear();
        app.prepare_scan();
        assert_loaded_kept(&app);
        app.note_path_edit();
        assert!(app.input_error.is_none());
        assert!(app.chosen_path.is_none());
        assert!(matches!(app.phase, Phase::Ready));
        assert_eq!(
            app.selected.as_deref(),
            Some(Path::new("/synthetic/notes.txt"))
        );
    }

    #[test]
    fn empty_path_with_nothing_on_screen_fails_and_drops_stale_state() {
        let mut app = SpaceTreeApp::new();
        app.autoscan = false;
        app.path_text.clear();
        app.chosen_path = None;
        app.phase = Phase::Idle;
        app.result = Some(result_with(node("/old", true, Vec::new())));
        app.selected = Some(PathBuf::from("/old/hidden.txt"));
        app.volume = volume_banner();
        app.zoom = Some(PathBuf::from("/old"));
        assert!(app.prepare_scan().is_none());
        assert_eq!(failure(&app.phase), Some(EMPTY_PATH_ERROR));
        assert!(app.input_error.is_none());
        assert!(app.result.is_none());
        assert!(app.selected.is_none());
        assert!(app.zoom.is_none());
        assert_eq!(app.volume.total, 0);
        assert!(app.volume.root_used.is_none());
    }

    #[test]
    fn ready_without_a_result_does_not_keep_a_hidden_selection() {
        let mut app = SpaceTreeApp::new();
        app.autoscan = false;
        app.path_text.clear();
        app.phase = Phase::Ready;
        app.selected = Some(PathBuf::from("/hidden"));
        app.volume = volume_banner();
        assert!(app.prepare_scan().is_none());
        assert_eq!(failure(&app.phase), Some(EMPTY_PATH_ERROR));
        assert!(app.input_error.is_none());
        assert!(app.selected.is_none());
        assert!(app.result.is_none());
        assert_eq!(app.volume.total, 0);
    }

    #[test]
    fn whitespace_path_starts_a_scan() {
        let mut app = loaded();
        app.path_text = " ".into();
        app.chosen_path = None;
        assert_eq!(app.prepare_scan().as_deref(), Some(Path::new(" ")));
        assert!(matches!(app.phase, Phase::Scanning(path) if path == Path::new(" ")));
        assert!(app.input_error.is_none());
        assert!(app.selected.is_none());
        assert!(app.result.is_none());
    }

    #[test]
    fn scanning_ignores_an_empty_path() {
        let mut app = loaded();
        app.phase = Phase::Scanning(PathBuf::from("/synthetic"));
        app.path_text.clear();
        app.volume.total = 42;
        assert!(app.prepare_scan().is_none());
        assert!(matches!(app.phase, Phase::Scanning(path) if path == Path::new("/synthetic")));
        assert!(app.input_error.is_none());
        assert_eq!(app.volume.total, 42);
        assert_eq!(
            app.selected.as_deref(),
            Some(Path::new("/synthetic/notes.txt"))
        );
    }

    #[test]
    fn retry_replaces_the_scan_and_drops_the_old_selection() {
        let mut app = loaded();
        app.path_text.clear();
        app.note_path_edit();
        app.prepare_scan();
        assert_loaded_kept(&app);
        app.path_text = "/next".into();
        app.note_path_edit();
        assert_eq!(app.prepare_scan().as_deref(), Some(Path::new("/next")));
        assert!(app.selected.is_none());
        assert!(app.result.is_none());
        assert!(app.input_error.is_none());
        assert_eq!(app.volume.total, 0);
        assert!(app.volume.root_used.is_none());

        let (tx, rx) = mpsc::channel();
        app.rx = Some(rx);
        tx.send(ScanUpdate::Finished(Ok(FinishedScan {
            result: result_with(node("/next", true, Vec::new())),
            legend: Vec::new(),
            ollama: BTreeMap::new(),
            sort: app.sort,
            descending: app.descending,
        })))
        .unwrap();
        app.poll_scan();
        assert!(matches!(app.phase, Phase::Ready));
        assert!(app.selected.is_none());
        assert!(app.input_error.is_none());
        assert_eq!(
            app.result.as_ref().map(|result| result.root.path.as_path()),
            Some(Path::new("/next"))
        );
    }

    #[test]
    fn volume_update_during_scan_keeps_the_early_banner_data() {
        let mut app = loaded();
        app.path_text = "/".into();
        app.chosen_path = Some(PathBuf::from("/"));
        assert_eq!(app.prepare_scan().as_deref(), Some(Path::new("/")));
        let (tx, rx) = mpsc::channel();
        app.rx = Some(rx);
        tx.send(ScanUpdate::Volume(VolumeSpace {
            total: 80_000,
            free: 30_000,
            available: Some(40_000),
            root_used: Some(50_000),
        }))
        .unwrap();
        app.poll_scan();
        assert!(matches!(app.phase, Phase::Scanning(_)));
        assert_eq!(app.volume.total, 80_000);
        assert_eq!(app.volume.root_used, Some(50_000));
        assert_eq!(app.volume.available, Some(40_000));
        assert!(app.selected.is_none());
        drop(tx);
    }

    #[test]
    fn failed_scan_and_disconnect_leave_no_selection() {
        let mut app = loaded();
        app.path_text = "/missing".into();
        app.chosen_path = None;
        assert!(app.prepare_scan().is_some());
        let (tx, rx) = mpsc::channel();
        app.rx = Some(rx);
        tx.send(ScanUpdate::Finished(Err("missing: not found".into())))
            .unwrap();
        app.poll_scan();
        assert_eq!(failure(&app.phase), Some("missing: not found"));
        assert!(app.selected.is_none());
        assert!(app.result.is_none());
        assert_eq!(app.volume.total, 0);
        assert!(app.input_error.is_none());

        let mut app = loaded();
        app.path_text = "/missing".into();
        app.chosen_path = None;
        assert!(app.prepare_scan().is_some());
        let (tx, rx) = mpsc::channel();
        app.rx = Some(rx);
        drop(tx);
        app.poll_scan();
        assert_eq!(failure(&app.phase), Some("scan thread ended unexpectedly"));
        assert!(app.selected.is_none());
        assert!(app.result.is_none());
        assert_eq!(app.volume.total, 0);
        assert!(app.volume.root_used.is_none());
        assert!(app.input_error.is_none());
    }

    #[test]
    fn enter_submits_only_from_the_path_field() {
        assert!(enter_submits_path(true, true));
        assert!(!enter_submits_path(true, false));
        assert!(!enter_submits_path(false, true));
        assert!(!enter_submits_path(false, false));
    }
}
