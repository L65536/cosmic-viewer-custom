// SPDX-License-Identifier: GPL-3.0-only

use crate::{
    fl, icon_cache_get,
    key_binds::{self, MenuAction, keyboard_shortcut_handler},
    menu::menu_bar,
    message::{
        ContextMessage, EditMessage, ImageMessage, NavMessage, UnsavedChoice, ViewerMessage,
    },
    watcher::WatcherEvent,
};
use cosmic::{
    Action, Application, ApplicationExt, Core, Element, Task, Theme,
    app::context_drawer,
    cosmic_config::CosmicConfigEntry,
    dialog::file_chooser::{self, FileFilter},
    iced::{
        self, Alignment, Background, Border, Color, Length, Point, Rectangle, Size, Subscription,
        Vector,
        advanced::graphics::text::{cosmic_text, font_system},
        alignment::{Horizontal, Vertical},
        clipboard, event, font,
        keyboard::{
            Modifiers,
            key::{Key, Named},
        },
        widget::{
            grid,
            scrollable::{AbsoluteOffset, scroll_to},
            sensor, stack,
        },
        window,
    },
    task::{self, future},
    theme::{self, Button},
    widget::{
        self, Column, Id, Row, Space, Toasts,
        about::About,
        button::{self, focus},
        canvas,
        color_picker::{
            self,
            ColorPickerUpdate::{self, AppliedColor, Cancel, ToggleColorPicker},
        },
        container, divider, dropdown, icon,
        image::Handle,
        menu::{KeyBind, menu_button},
        mouse_area, nav_bar, popover, scrollable, segmented_button, segmented_control,
        space::horizontal,
        text, toaster,
    },
};
use image::DynamicImage;
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs::OpenOptions,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use viewer_canvas::{CanvasImage, CanvasMessage, ToolKind, ViewportManager};
use viewer_config::{AppTheme, ViewerConfig};
use viewer_core::{
    ArchiveCatalog, CachedImage, ClipboardImage, ImageCache, NavState, archive_read_queue_is_full,
    get_image_dir, image_mime_type, is_supported_archive, is_supported_image,
    load_archive_cover_thumbnail, load_image, load_thumbnail, read_dpi, scan_dir,
};
use viewer_toolbar::{ItemPriority, ToolbarItem, ToolbarMode, responsive_toolbar};
use viewer_tools::{
    FONT_SIZE_PRESETS_PT, ToolOperation,
    annotate::{
        AnnotateColor, AnnotateTool, HighlighterPreview, PenPreview, ShapeKind, ShapePreview,
        TextDragHandle, TextOperation, TextPreview,
        tool::{FONT_SIZE_LABELS, pt_to_px},
    },
    crop::{CropOperation, CropRatio, CropSelection},
    rotate::{RotateDirection, RotateOperation},
};
use viewer_widgets::dashed_shape::DashedBorder;

/// A deferred action that leaves the current (dirty) image, held until the
/// unsaved-edits prompt is resolved. `Replay` re-dispatches the original message
/// once the edits are saved or discarded; `Quit` closes the window.
enum PendingAction {
    Replay(Box<ViewerMessage>),
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextStyle {
    Bold,
    Italic,
    Underline,
}

const ARCHIVE_CACHE_BUDGET: u64 = 256 * 1024 * 1024;
const ARCHIVE_TEXTURE_LIMIT: u64 = 2048;
const FOLDER_SIDEBAR_WIDTH: f32 = 220.0;

fn page_turn_allowed(last_turn: Option<Instant>, now: Instant, delay: Duration) -> bool {
    last_turn.is_none_or(|last| now.duration_since(last) >= delay)
}

fn archive_display_request_allowed(
    queued_index: Option<usize>,
    last_displayed_at: Option<Instant>,
    read_queue_full: bool,
    delay: Duration,
    now: Instant,
) -> bool {
    queued_index.is_none()
        && !read_queue_full
        && last_displayed_at
            .is_none_or(|shown_at| now.duration_since(shown_at) >= delay)
}

fn adjust_page_turn_delay(delay_ms: u64, faster: bool) -> u64 {
    if faster {
        delay_ms.saturating_sub(10).max(10)
    } else {
        delay_ms.saturating_add(10)
    }
}

struct ArchiveCachedImage {
    handle: Handle,
    image: DynamicImage,
    width: u32,
    height: u32,
}

struct ArchiveView {
    catalog: ArchiveCatalog,
    generation: u64,
    index: usize,
    display_queue_index: Option<usize>,
    last_displayed_at: Option<Instant>,
    cache: HashMap<usize, ArchiveCachedImage>,
    pending: HashSet<usize>,
}

fn viewing_position_index(total: usize, digit: usize) -> Option<usize> {
    (total > 0 && (1..=9).contains(&digit))
        .then(|| (total - 1) / 10 * digit + (total - 1) % 10 * digit / 10)
}

fn left_sidebar_edge_visible(x: f32, width: f32) -> bool {
    if width <= 0.0 || !(0.0..=width).contains(&x) {
        return false;
    }
    let edge_width = width * 0.1;
    x <= edge_width
}

fn slideshow_next_index(current: Option<usize>, total: usize) -> Option<usize> {
    (total > 0).then(|| {
        current
            .filter(|index| *index < total)
            .map_or(0, |index| (index + 1) % total)
    })
}

fn visible_item_scroll_offset(
    item_top: f32,
    item_height: f32,
    viewport_top: f32,
    viewport_height: f32,
) -> Option<f32> {
    if item_top < viewport_top {
        Some(item_top)
    } else if item_top + item_height > viewport_top + viewport_height {
        Some((item_top + item_height - viewport_height).max(0.0))
    } else {
        None
    }
}

fn archive_sidebar_width(window_width: Option<f32>) -> f32 {
    // Match libcosmic's context drawer sizing, reserving its 360px content and
    // 8px padding plus the 280px navigation bar and 8px padding.
    window_width.map_or(344.0, |width| (width - 656.0).clamp(344.0, 480.0))
}

fn archive_list_label(path: &Path, size: u64) -> String {
    let filename = path
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    format!("{filename} {}MB", size / (1024 * 1024))
}

fn recycle_log_line(date: &str, filename: &str, recovered: bool) -> String {
    if recovered {
        format!("{date} {filename} RECOVERD")
    } else {
        format!("{date} {filename}")
    }
}

fn log_recycled_file(path: &Path, recovered: bool) -> std::io::Result<()> {
    let home = dirs::home_dir().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "home directory is unavailable",
        )
    })?;
    let filename = path.file_name().unwrap_or_default().to_string_lossy();
    let line = recycle_log_line(
        &chrono::Local::now().format("%Y-%m-%d").to_string(),
        &filename,
        recovered,
    );
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("recycled_by_image_viewer.log"))?;
    writeln!(log, "{line}")
}

fn archive_cached_image_bytes(image: &ArchiveCachedImage) -> u64 {
    let width = u64::from(image.image.width());
    let height = u64::from(image.image.height());
    let decoded = width * height * u64::from(image.image.color().bytes_per_pixel());
    let texture = width.min(ARCHIVE_TEXTURE_LIMIT) * height.min(ARCHIVE_TEXTURE_LIMIT) * 4;
    decoded + texture
}

fn next_archive_in_directory(
    archive_path: &Path,
    include_hidden: bool,
) -> std::io::Result<Option<PathBuf>> {
    let directory = archive_path
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let current_name = archive_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    let archives = scan_archive_files(directory, include_hidden)?
        .into_iter()
        .map(|(path, _)| path)
        .filter(|path| path.file_name() != archive_path.file_name())
        .collect::<Vec<_>>();
    Ok(archives
        .iter()
        .find(|path| {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase()
                > current_name
        })
        .cloned()
        .or_else(|| archives.into_iter().next()))
}

fn scan_archive_files(
    directory: &Path,
    include_hidden: bool,
) -> std::io::Result<Vec<(PathBuf, u64)>> {
    let mut archives = std::fs::read_dir(directory)?
        .map(|entry| {
            let entry = entry?;
            let path = entry.path();
            let metadata = entry.metadata()?;
            let is_hidden = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with('.'));
            Ok((path, metadata.is_file(), metadata.len(), is_hidden))
        })
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|(path, is_file, size, is_hidden)| {
            (is_file && (include_hidden || !is_hidden) && is_supported_archive(&path))
                .then_some((path, size))
        })
        .collect::<Vec<_>>();
    archives.sort_by(|(left, _), (right, _)| {
        let left_name = left
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        let right_name = right
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        left_name.cmp(&right_name).then_with(|| {
            left.file_name()
                .unwrap_or_default()
                .cmp(right.file_name().unwrap_or_default())
        })
    });
    Ok(archives)
}

fn scan_folder_entries(
    directory: &Path,
    include_hidden: bool,
) -> std::io::Result<Vec<(PathBuf, String)>> {
    let mut folders = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if (!include_hidden && name.starts_with('.')) || !entry.file_type()?.is_dir() {
            continue;
        }

        let mut archives = 0;
        let mut images = 0;
        let mut subfolders = 0;
        for child in std::fs::read_dir(&path)? {
            let child = child?;
            let child_path = child.path();
            if !include_hidden
                && child
                    .file_name()
                    .to_str()
                    .is_some_and(|child_name| child_name.starts_with('.'))
            {
                continue;
            }
            let file_type = child.file_type()?;
            if file_type.is_dir() {
                subfolders += 1;
            } else if file_type.is_file() {
                if is_supported_archive(&child_path) {
                    archives += 1;
                } else if is_supported_image(&child_path) {
                    images += 1;
                }
            }
        }

        let (count, plural_kind, singular_kind) = if archives > 0 {
            (archives, "archives", "archive")
        } else if images > 0 {
            (images, "images", "image")
        } else if subfolders > 0 {
            (subfolders, "sub folders", "sub folder")
        } else {
            (0, "items", "item")
        };
        let kind = if count == 1 {
            singular_kind
        } else {
            plural_kind
        };
        folders.push((path, format!("{name}({count} {kind})")));
    }
    folders.sort_by(|(left, _), (right, _)| {
        let left_name = left.file_name().unwrap_or_default().to_string_lossy();
        let right_name = right.file_name().unwrap_or_default().to_string_lossy();
        left_name
            .to_lowercase()
            .cmp(&right_name.to_lowercase())
            .then_with(|| left_name.cmp(&right_name))
    });
    Ok(folders)
}

// reason: independent UI toggle flags (text styles, popups, fullscreen, prefs);
// grouping into a bitflags type would obscure their distinct meanings.
#[allow(clippy::struct_excessive_bools)]
pub struct CosmicViewer {
    core: Core,
    cur_scroll: Option<iced::widget::scrollable::Viewport>,
    hovered_item: Option<usize>,
    key_binds: HashMap<KeyBind, MenuAction>,
    config: ViewerConfig,
    app_themes: Vec<String>,
    nav: NavState,
    archive: Option<ArchiveView>,
    archive_files: Vec<(PathBuf, u64)>,
    folder_list_dir: Option<PathBuf>,
    folder_entries: Vec<(PathBuf, String)>,
    selected_folder: Option<PathBuf>,
    folder_list_generation: u64,
    folder_open_generation: u64,
    archive_cover_unavailable: HashSet<PathBuf>,
    archive_opening: bool,
    archive_generation: u64,
    archive_nav_bar_was_active: Option<bool>,
    nav_auto_visible: bool,
    pointer_position: Option<Point>,
    nav_bar_model: nav_bar::Model,
    cache: ImageCache,
    nav_handles: Vec<Option<Handle>>,
    scroll_id: Id,
    last_wheel_page: Option<Instant>,
    last_keyboard_page: Option<Instant>,
    page_turn_delay_ms: u64,
    slideshow_active: bool,
    viewport: ViewportManager,
    context_page: Option<ContextMessage>,
    context_menu_position: Option<Point>,
    annotate_tool: AnnotateTool,
    annotate_color: AnnotateColor,
    annotate_stroke_size: f32,
    crop_ratio: CropRatio,
    crop_ratio_popup: bool,
    text_editing: bool,
    move_target: Option<usize>,
    move_start: Option<Point>,
    font_families: Vec<&'static str>,
    text_font_family: &'static str,
    text_font_index: Option<usize>,
    text_font_size: f32,
    text_bold: bool,
    text_italic: bool,
    text_underline: bool,
    text_alignment: Horizontal,
    text_style_model: segmented_button::MultiSelectModel,
    text_align_model: segmented_button::SingleSelectModel,
    show_text_format_menu: bool,
    shape_popup: bool,
    stroke_popup: bool,
    color_picker: cosmic::widget::ColorPickerModel,
    has_custom_color: bool,
    selected_shape: AnnotateTool,
    window_width: Option<f32>,
    window_height: Option<f32>,
    is_fullscreen: bool,
    saved_nav_toggled: bool,
    wallpaper_dialog: Option<PathBuf>,
    delete_dialog: Option<PathBuf>,
    /// Pending leave-action awaiting the unsaved-edits prompt's resolution.
    unsaved_dialog: Option<PendingAction>,
    available_outputs: Vec<String>,
    watcher_rescan_pending: bool,
    was_narrow: bool,
    toasts: Toasts<ViewerMessage>,
    about: About,
}

fn trim_archive_cache(archive: &mut ArchiveView) {
    let center = archive.display_queue_index.unwrap_or(archive.index);
    let start = center.saturating_sub(3);
    let end = center
        .saturating_add(3)
        .min(archive.catalog.entries().len().saturating_sub(1));
    archive
        .cache
        .retain(|index, _| *index >= start && *index <= end);

    let mut total_bytes = archive
        .cache
        .values()
        .map(archive_cached_image_bytes)
        .sum::<u64>();
    while total_bytes > ARCHIVE_CACHE_BUDGET {
        let backward = archive
            .cache
            .keys()
            .filter(|index| **index < center)
            .min()
            .copied();
        let forward = archive
            .cache
            .keys()
            .filter(|index| **index > center)
            .max()
            .copied();
        let victim = backward
            .or(forward)
            .or_else(|| archive.cache.keys().next().copied());
        let Some(victim) = victim else {
            break;
        };
        if let Some(image) = archive.cache.remove(&victim) {
            total_bytes = total_bytes.saturating_sub(archive_cached_image_bytes(&image));
        }
    }
}

impl CosmicViewer {
    fn has_sidebar_content(&self) -> bool {
        self.folder_list_dir.is_some() || self.archive.is_some() || self.viewport.image().is_some()
    }

    fn load_folder_list(&mut self, directory: PathBuf) -> Task<Action<ViewerMessage>> {
        self.folder_list_generation = self.folder_list_generation.wrapping_add(1);
        let generation = self.folder_list_generation;
        self.folder_list_dir = Some(directory.clone());
        self.folder_entries.clear();
        let include_hidden = self.config.show_hidden_files;

        future(async move {
            let scan_directory = directory.clone();
            let result = tokio::task::spawn_blocking(move || {
                scan_folder_entries(&scan_directory, include_hidden)
            })
            .await
            .map_err(|error| format!("Failed to scan folders: {error}"))
            .and_then(|result| result.map_err(|error| format!("Failed to scan folders: {error}")));
            Action::App(ViewerMessage::FolderListScanned(
                generation, directory, result,
            ))
        })
    }

    fn load_folder_list_for_current_directory(
        &mut self,
        directory: PathBuf,
    ) -> Task<Action<ViewerMessage>> {
        let list_directory = directory
            .parent()
            .map_or_else(|| directory.clone(), Path::to_path_buf);
        self.selected_folder = Some(directory);
        self.load_folder_list(list_directory)
    }

    fn folder_sidebar(&self) -> Element<'_, Action<ViewerMessage>> {
        let Some(list_directory) = self.folder_list_dir.as_ref() else {
            return Space::new()
                .width(Length::Fixed(self.folder_sidebar_width()))
                .into();
        };

        let folder_row = |label: String, path: PathBuf, is_parent: bool, selected: bool| {
            let row = container(text(label))
                .width(Length::Fill)
                .padding([7.0, 9.0])
                .style(move |_| container::Style {
                    background: Some(Background::Color(if selected {
                        Color::from_rgb(0.20, 0.32, 0.48)
                    } else {
                        Color::TRANSPARENT
                    })),
                    text_color: Some(Color::WHITE),
                    ..Default::default()
                });
            let message = if is_parent {
                ViewerMessage::FolderListUp(path)
            } else {
                ViewerMessage::FolderSelected(path)
            };
            mouse_area(row).on_press(Action::App(message))
        };

        let mut rows = Column::new();
        if let Some(parent) = list_directory.parent() {
            rows = rows.push(folder_row(
                "..".to_string(),
                parent.to_path_buf(),
                true,
                false,
            ));
        }
        for (path, label) in &self.folder_entries {
            rows = rows.push(folder_row(
                label.clone(),
                path.clone(),
                false,
                self.selected_folder.as_ref() == Some(path),
            ));
        }

        container(scrollable(rows).height(Length::Fill))
            .width(Length::Fixed(self.folder_sidebar_width()))
            .height(Length::Fill)
            .style(|_| container::Style {
                background: Some(Background::Color(Color::from_rgb(0.08, 0.08, 0.08))),
                text_color: Some(Color::WHITE),
                ..Default::default()
            })
            .into()
    }

    fn hide_sidebars(&mut self) {
        self.nav_auto_visible = false;
        self.core.nav_bar_set_toggled(false);
        self.context_page = None;
        self.set_show_context(false);
    }

    fn update_sidebar_hover(&mut self, position: Point) {
        let previous_position = self.pointer_position.replace(position);
        if !self.has_sidebar_content() {
            self.hide_sidebars();
            return;
        }

        let edge_visible = |position: Point| {
            self.window_width
                .is_some_and(|width| left_sidebar_edge_visible(position.x, width))
        };
        let left_edge = edge_visible(position);
        let previous_left_edge = previous_position.is_some_and(edge_visible);

        if left_edge && !previous_left_edge {
            self.nav_auto_visible = true;
            self.core.nav_bar_set_toggled(true);
        }
    }

    fn is_archive_mode(&self) -> bool {
        self.archive.is_some() || self.archive_opening
    }

    #[allow(clippy::cast_precision_loss)]
    fn image_sidebar_panel_width(&self) -> f32 {
        let space_xxs = f32::from(theme::active().cosmic().spacing.space_xxs);
        space_xxs.mul_add(2.0, self.config.thumbnail_size.pixels() as f32) + 36.0
    }

    fn folder_sidebar_width(&self) -> f32 {
        if self.is_narrow() {
            self.window_width.map_or(FOLDER_SIDEBAR_WIDTH, |width| {
                (width * 0.45).clamp(120.0, FOLDER_SIDEBAR_WIDTH)
            })
        } else {
            FOLDER_SIDEBAR_WIDTH
        }
    }

    fn archive_panel_width(&self) -> f32 {
        if self.is_narrow() {
            let spacing = f32::from(theme::active().cosmic().spacing.space_xxs);
            self.window_width.map_or(0.0, |width| {
                (width - self.folder_sidebar_width() - spacing).max(0.0)
            })
        } else {
            archive_sidebar_width(self.window_width)
        }
    }

    fn selected_index(&self) -> Option<usize> {
        self.archive
            .as_ref()
            .and_then(|archive| {
                (archive.index < archive.catalog.entries().len()).then_some(archive.index)
            })
            .or_else(|| self.nav.index())
    }

    fn image_total(&self) -> usize {
        self.archive.as_ref().map_or_else(
            || self.nav.total(),
            |archive| archive.catalog.entries().len(),
        )
    }

    /// The current image has committed edits (crop/rotate/annotations) not yet saved.
    fn has_unsaved_edits(&self) -> bool {
        !self.viewport.operations().is_empty()
    }

    /// If the current image is dirty, stash `replay` behind the unsaved-edits prompt
    /// and return `true` (caller should abort). Otherwise return `false` (proceed).
    fn guard_unsaved(&mut self, replay: ViewerMessage) -> bool {
        if self.has_unsaved_edits() {
            self.unsaved_dialog = Some(PendingAction::Replay(Box::new(replay)));
            true
        } else {
            false
        }
    }

    /// Carry out the action deferred by the prompt once edits are saved/discarded.
    fn resolve_pending(&mut self) -> Task<Action<ViewerMessage>> {
        match self.unsaved_dialog.take() {
            Some(PendingAction::Replay(msg)) => self.update(*msg),
            Some(PendingAction::Quit) => self.update(ViewerMessage::Quit),
            None => Task::none(),
        }
    }

    fn is_narrow(&self) -> bool {
        // Tie "narrow" to libcosmic's own condensed breakpoint (the point it would hide the main
        // content, ~360px content width). A separate, narrower threshold left a gap band where the
        // framework hid the content but the app still drew the nav as a fixed column, so the main
        // view vanished (#32).
        self.core().is_condensed()
    }

    fn save_last_color(&mut self) {
        let c = self.annotate_color.0;
        self.config.last_color = Some([c.r, c.g, c.b, c.a]);
        if let Ok(config_handle) = viewer_config::config() {
            let _ = self.config.write_entry(&config_handle);
        }
    }

    fn reload_image_list(&self) -> Task<Action<ViewerMessage>> {
        if self.is_archive_mode() {
            return Task::none();
        }
        let include_hidden = self.config.show_hidden_files;
        let sort_mode = self.config.sort_mode;
        let sort_order = self.config.sort_order;

        let dir = self.nav.current().map_or_else(
            || self.nav.dir().map(std::path::Path::to_path_buf),
            |current| get_image_dir(current),
        );

        if let Some(dir) = dir {
            return future(async move {
                let images = scan_dir(&dir, include_hidden, sort_mode, sort_order).await;
                Action::App(ViewerMessage::Nav(NavMessage::DirectoryRefreshed(images)))
            });
        }

        Task::none()
    }

    fn open_path(&mut self, path: PathBuf) -> Task<Action<ViewerMessage>> {
        self.last_wheel_page = None;
        self.last_keyboard_page = None;
        let folder_list_task = get_image_dir(&path).map_or_else(Task::none, |directory| {
            self.load_folder_list_for_current_directory(directory)
        });
        if path.is_file() && is_supported_archive(&path) {
            self.archive_generation = self.archive_generation.wrapping_add(1);
            let generation = self.archive_generation;
            self.archive = None;
            self.archive_files.clear();
            self.archive_cover_unavailable.clear();
            self.archive_opening = true;
            if self.archive_nav_bar_was_active.is_none() {
                self.archive_nav_bar_was_active =
                    Some(self.core.nav_bar_active() && self.config.show_navbar);
            }
            self.hide_sidebars();
            self.nav = NavState::new();
            self.nav_handles.clear();
            self.cache.clear_full();
            self.cache.clear_pending_thumbnails();
            self.viewport.cancel_tool();
            self.viewport.revert_all();
            self.viewport.set_image(None, None);
            self.context_menu_position = None;

            let archive_path = path.clone();
            let archive_directory = path
                .parent()
                .filter(|directory| !directory.as_os_str().is_empty())
                .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
            let include_hidden = self.config.show_hidden_files;
            let title = format!(
                "{} - {}",
                path.file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned()),
                fl!("app-name")
            );
            let title_task = self
                .core
                .main_window_id()
                .map_or_else(Task::none, |window_id| {
                    self.set_window_title(title, window_id)
                });

            return Task::batch([
                future(async move {
                    let result = ArchiveCatalog::open(archive_path)
                        .await
                        .map_err(|error| error.to_string());
                    Action::App(ViewerMessage::ArchiveOpened(generation, result))
                }),
                future(async move {
                    let result = scan_archive_files(&archive_directory, include_hidden)
                        .map_err(|error| format!("Failed to scan archive files: {error}"));
                    Action::App(ViewerMessage::ArchiveFilesScanned(generation, result))
                }),
                folder_list_task,
                title_task,
            ]);
        }

        self.archive_generation = self.archive_generation.wrapping_add(1);
        let generation = self.archive_generation;
        self.archive = None;
        self.archive_files.clear();
        self.archive_cover_unavailable.clear();
        self.archive_opening = false;
        if let Some(nav_bar_was_active) = self.archive_nav_bar_was_active.take() {
            self.core
                .nav_bar_set_toggled(nav_bar_was_active || self.nav_auto_visible);
        }

        if let Some(dir) = get_image_dir(&path) {
            let select = path.is_file().then_some(path);
            let include_hidden = self.config.show_hidden_files;
            let sort_mode = self.config.sort_mode;
            let sort_order = self.config.sort_order;
            let dir_clone = dir.clone();

            let title = match select.as_ref() {
                Some(tab) => tab
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_default(),
                None => "No Open File".to_string(),
            };

            let window_title = format!("{title} - {}", fl!("app-name"));
            Task::batch([
                if let Some(window_id) = self.core.main_window_id() {
                    self.set_window_title(window_title, window_id)
                } else {
                    Task::none()
                },
                future(async move {
                    let images = scan_dir(&dir, include_hidden, sort_mode, sort_order).await;
                    Action::App(ViewerMessage::Nav(NavMessage::ScanComplete(
                        dir_clone, images, select, generation,
                    )))
                }),
                folder_list_task,
            ])
        } else if path.is_file()
            && is_supported_image(&path)
            && path
                .file_name()
                .is_some_and(|name| !name.to_str().is_some_and(|name| name.starts_with('.')))
        {
            task::message(Action::App(ViewerMessage::Nav(NavMessage::ScanComplete(
                path.parent().unwrap().to_path_buf(),
                vec![path.clone()],
                Some(path),
                generation,
            ))))
        } else {
            Task::none()
        }
    }

    fn load_archive_window(&mut self) -> Task<Action<ViewerMessage>> {
        let Some(archive) = self.archive.as_mut() else {
            return Task::none();
        };
        let total = archive.catalog.entries().len();
        let center = archive.display_queue_index.unwrap_or(archive.index);
        if center >= total {
            return Task::none();
        }

        trim_archive_cache(archive);
        let generation = archive.generation;
        let catalog = archive.catalog.clone();
        let end = (center + 4).min(total);
        let mut tasks = Vec::new();
        for index in center..end {
            if archive.cache.contains_key(&index) || !archive.pending.insert(index) {
                continue;
            }
            let catalog = catalog.clone();
            tasks.push(future(async move {
                let result = catalog
                    .load_image(index)
                    .await
                    .map_err(|error| error.to_string());
                Action::App(ViewerMessage::ArchiveImageLoaded(generation, index, result))
            }));
        }

        let archive_name = archive
            .catalog
            .path()
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let member_name = archive
            .catalog
            .entries()
            .get(archive.index)
            .map_or_else(String::new, |entry| entry.name.clone());
        let title = if member_name.is_empty() {
            format!("{archive_name} - {}", fl!("app-name"))
        } else {
            format!("{archive_name} / {member_name} - {}", fl!("app-name"))
        };
        let title_task = self
            .core
            .main_window_id()
            .map_or_else(Task::none, |window_id| {
                self.set_window_title(title, window_id)
            });

        if tasks.is_empty() {
            return title_task;
        }
        Task::batch(tasks).chain(title_task)
    }

    fn select_archive_image(&mut self, index: usize) -> Task<Action<ViewerMessage>> {
        if self.archive.as_ref().is_some_and(|archive| {
            !archive_display_request_allowed(
                archive.display_queue_index,
                archive.last_displayed_at,
                archive_read_queue_is_full(),
                Duration::from_millis(self.page_turn_delay_ms),
                Instant::now(),
            )
        }) {
            return Task::none();
        }

        let Some(archive) = self.archive.as_mut() else {
            return Task::none();
        };
        if index >= archive.catalog.entries().len() {
            return Task::none();
        }
        if let Some(cached) = archive.cache.get(&index) {
            archive.index = index;
            archive.display_queue_index = None;
            archive.last_displayed_at = Some(Instant::now());
            self.viewport.set_image(
                Some(CanvasImage {
                    handle: cached.handle.clone(),
                    width: cached.width,
                    height: cached.height,
                }),
                None,
            );
        } else {
            archive.display_queue_index = Some(index);
        }
        trim_archive_cache(archive);
        self.viewport.cancel_tool();
        self.text_editing = false;

        self.load_archive_window()
    }

    fn page_target(&self, next: bool) -> Option<usize> {
        let total = self.image_total();
        if total == 0 {
            return None;
        }

        let current = self.selected_index().unwrap_or(0).min(total - 1);
        let target = if next {
            (current + 1).min(total - 1)
        } else {
            current.saturating_sub(1)
        };
        (target != current).then_some(target)
    }

    fn navigate_to_page(&mut self, index: usize) -> Task<Action<ViewerMessage>> {
        if self.is_archive_mode() {
            return self.update(ViewerMessage::Nav(NavMessage::GridActivate(index)));
        }

        let offset = self.grid_scroll_offset(index);
        Task::batch(vec![
            self.update(ViewerMessage::Nav(NavMessage::GridFocus(index))),
            self.update(ViewerMessage::Nav(NavMessage::GridScroll(offset))),
            self.update(ViewerMessage::Nav(NavMessage::GridActivate(index))),
        ])
    }

    fn turn_page_from_wheel(&mut self, next: bool) -> Task<Action<ViewerMessage>> {
        let Some(index) = self.page_target(next) else {
            return Task::none();
        };
        let now = Instant::now();
        if !page_turn_allowed(
            self.last_wheel_page,
            now,
            Duration::from_millis(self.page_turn_delay_ms),
        ) {
            return Task::none();
        }

        self.last_wheel_page = Some(now);
        self.navigate_to_page(index)
    }

    fn turn_page_from_keyboard(&mut self, next: bool) -> Task<Action<ViewerMessage>> {
        let Some(index) = self.page_target(next) else {
            return Task::none();
        };
        let now = Instant::now();
        if !page_turn_allowed(
            self.last_keyboard_page,
            now,
            Duration::from_millis(self.page_turn_delay_ms),
        ) {
            return Task::none();
        }

        self.last_keyboard_page = Some(now);
        self.navigate_to_page(index)
    }

    // reason: thumbnail size and grid index are small in-range counts; exact as f32.
    #[allow(clippy::cast_precision_loss)]
    fn grid_scroll_offset(&self, idx: usize) -> f32 {
        let thumb_size = self.config.thumbnail_size.pixels() as f32;
        let button_padding = 8.0;
        let cell_size = thumb_size + (button_padding * 2.0);
        let row_spacing = 8.0;
        idx as f32 * (cell_size + row_spacing)
    }

    #[allow(clippy::cast_precision_loss)]
    fn scroll_image_into_view(&self, idx: usize) -> Task<Action<ViewerMessage>> {
        let item_top = self.grid_scroll_offset(idx);
        let item_height = self.config.thumbnail_size.pixels() as f32;
        let target = self.cur_scroll.as_ref().map_or(Some(item_top), |viewport| {
            visible_item_scroll_offset(
                item_top,
                item_height,
                viewport.absolute_offset().y,
                viewport.bounds().height,
            )
        });

        target.map_or_else(Task::none, |y| {
            scroll_to(
                self.scroll_id.clone(),
                AbsoluteOffset {
                    x: Some(0.0),
                    y: Some(y),
                },
            )
        })
    }

    #[allow(clippy::cast_precision_loss)]
    fn scroll_archive_into_view(&self) -> Task<Action<ViewerMessage>> {
        let Some(archive) = &self.archive else {
            return Task::none();
        };
        let Some(index) = self
            .archive_files
            .iter()
            .position(|(path, _)| path.file_name() == archive.catalog.path().file_name())
        else {
            return Task::none();
        };

        let cover_size = self.config.thumbnail_size.pixels().clamp(1, 96) as f32;
        let row_height = cover_size + 14.0;
        scroll_to(
            self.scroll_id.clone(),
            AbsoluteOffset {
                x: Some(0.0),
                y: Some(index as f32 * row_height),
            },
        )
    }

    fn rebuild_nav_handles(&mut self) {
        self.nav_handles = self
            .nav
            .images()
            .iter()
            .map(|path| self.cache.get_thumbnail(path))
            .collect();
    }

    /// Rebuild the working image.
    /// Used after dimension-changing operations like crop and rotate.
    fn rebuild_working_image(&mut self) {
        let original = self
            .nav
            .current()
            .and_then(|path| self.cache.get_full(path))
            .map(|cached| cached.image);

        if let Some(mut base) = original {
            for op in self.viewport.operations() {
                if let Some(rotate) = op.as_any().downcast_ref::<RotateOperation>() {
                    base = match rotate.direction {
                        RotateDirection::Left => base.rotate270(),
                        RotateDirection::Right => base.rotate90(),
                    };
                } else if let Some(crop) = op.as_any().downcast_ref::<CropOperation>() {
                    base = crop_to_region(&base, crop.region);
                }
            }

            if let Some(img) = self.viewport.working_image_mut() {
                *img = base;
            }

            self.viewport.rebuild_display();
        }
    }

    fn load_nearby_thumbnails(&self, center: usize, radius: usize) -> Task<Action<ViewerMessage>> {
        let max_size = self.config.thumbnail_size.pixels();
        let images = self.nav.images();
        let total = images.len();

        let start = center.saturating_sub(radius);
        let end = (center + radius + 1).min(total);

        let tasks: Vec<_> = images[start..end]
            .iter()
            .filter(|path| {
                self.cache.get_thumbnail(path).is_none() && !self.cache.is_thumbnail_pending(path)
            })
            .map(|path| {
                self.cache.set_thumbnail_pending(path.clone());
                let cache = self.cache.clone();
                let path = path.clone();
                future(async move {
                    match load_thumbnail(path.clone(), max_size).await {
                        Ok(loaded) => {
                            cache.insert_thumbnail(loaded.path.clone(), loaded.handle);
                            Action::App(ViewerMessage::Image(ImageMessage::ThumbnailReady(
                                loaded.path,
                                loaded.width,
                                loaded.height,
                            )))
                        }
                        Err(_) => Action::App(ViewerMessage::Image(ImageMessage::LoadError(path))),
                    }
                })
            })
            .collect();

        if tasks.is_empty() {
            Task::none()
        } else {
            Task::batch(tasks)
        }
    }

    fn load_nearby_archive_covers(
        &self,
        center: usize,
        radius: usize,
    ) -> Task<Action<ViewerMessage>> {
        let max_size = self.config.thumbnail_size.pixels().clamp(1, 96);
        let total = self.archive_files.len();
        let start = center.saturating_sub(radius);
        let end = center.saturating_add(radius).saturating_add(1).min(total);
        let generation = self.archive_generation;
        let tasks: Vec<_> = self.archive_files[start..end]
            .iter()
            .filter(|(path, _)| {
                self.cache.get_thumbnail(path).is_none()
                    && !self.cache.is_thumbnail_pending(path)
                    && !self.archive_cover_unavailable.contains(path)
            })
            .map(|(path, _)| {
                self.cache.set_thumbnail_pending(path.clone());
                let path = path.clone();
                future(async move {
                    let result = load_archive_cover_thumbnail(path.clone(), max_size)
                        .await
                        .map_err(|error| error.to_string());
                    Action::App(ViewerMessage::ArchiveCoverLoaded(
                        generation, path, result,
                    ))
                })
            })
            .collect();

        if tasks.is_empty() {
            Task::none()
        } else {
            Task::batch(tasks)
        }
    }

    fn load_full_image(&mut self, path: PathBuf) -> Task<Action<ViewerMessage>> {
        let window_title = format!(
            "{} - {}",
            path.file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_default(),
            fl!("app-name")
        );
        let window_title = if let Some(window_id) = self.core.main_window_id() {
            self.set_window_title(window_title.clone(), window_id)
        } else {
            Task::none()
        };
        if self.cache.get_full(&path).is_some() || self.cache.is_pending(&path) {
            return window_title;
        }

        self.cache.set_pending(path.clone());
        let cache = self.cache.clone();

        future(async move {
            match load_image(path.clone()).await {
                Ok(loaded) => {
                    cache.insert_full(
                        loaded.path.clone(),
                        CachedImage {
                            handle: loaded.handle,
                            image: loaded.image,
                            width: loaded.width,
                            height: loaded.height,
                        },
                    );
                    Action::App(ViewerMessage::Image(ImageMessage::ImageReady(loaded.path)))
                }
                Err(_) => Action::App(ViewerMessage::Image(ImageMessage::LoadError(path))),
            }
        })
        .chain(window_title)
    }

    fn image_details_page(&self) -> Element<'_, ViewerMessage> {
        let spacing = cosmic::theme::active().cosmic().spacing;
        let mut content = Column::new().spacing(spacing.space_m);

        if let Some(archive) = &self.archive {
            let Some(entry) = archive.catalog.entries().get(archive.index) else {
                return content.push(text::body("No image loaded")).into();
            };
            content = content
                .push(text::heading(entry.name.clone()))
                .push(detail_row(
                    fl!("image-folder"),
                    archive.catalog.path().display().to_string(),
                ))
                .push(detail_row(
                    fl!("image-file-size"),
                    format_file_size(entry.size),
                ));
            if let Some(image) = archive.cache.get(&archive.index) {
                content = content.push(detail_row(
                    fl!("image-size"),
                    format!("{} x {}", image.width, image.height),
                ));
            }
            return content.into();
        }

        let Some(path) = self.nav.current() else {
            return content.push(text::body("No image loaded")).into();
        };

        // File name
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            content = content.push(text::heading(name));
        }

        // Type
        if let Some(ext) = path.extension().and_then(|ext| ext.to_str()) {
            content = content.push(detail_row(fl!("image-type"), friendly_type_name(ext)));
        }

        // File metadata (size, timestamps)
        if let Ok(meta) = std::fs::metadata(path) {
            content = content.push(detail_row(
                fl!("image-file-size"),
                format_file_size(meta.len()),
            ));

            if let Ok(created) = meta.created() {
                content = content.push(detail_row(
                    fl!("image-created"),
                    format_system_time(created),
                ));
            }

            if let Ok(modified) = meta.modified() {
                content = content.push(detail_row(
                    fl!("image-modified"),
                    format_system_time(modified),
                ));
            }

            if let Ok(accessed) = meta.accessed() {
                content = content.push(detail_row(
                    fl!("image-accessed"),
                    format_system_time(accessed),
                ));
            }
        }

        // Image dimensions
        if let Some(cached) = self.cache.get_full(path) {
            content = content.push(detail_row(
                fl!("image-size"),
                format!("{} x {}", cached.width, cached.height),
            ));
        }

        // DPI (JPEG/TIFF only)
        if let Some(dpi) = read_dpi(path) {
            content = content.push(detail_row(fl!("image-dpi"), format!("{dpi} pixels/inch")));
        }

        // Folder name
        if let Some(name) = path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
        {
            content = content.push(detail_row(fl!("image-folder"), name.to_string()));
        }

        content.into()
    }

    fn build_context_menu_element(&self) -> Element<'_, ViewerMessage> {
        let menu_item = |label: String, message: ViewerMessage| {
            menu_button(vec![text(label).into()]).on_press(message)
        };

        let mut items = Column::new();
        if !self.is_archive_mode() {
            items = items
                .push(menu_item(
                    fl!("menu-open-containing"),
                    ViewerMessage::OpenContaining,
                ))
                .push(menu_item(
                    fl!("menu-copy-to-clipboard"),
                    ViewerMessage::CopyToClipboard,
                ))
                .push(menu_item(
                    fl!("menu-copy-file-path"),
                    ViewerMessage::CopyFilePath,
                ))
                .push(menu_item(
                    fl!("menu-revert-all"),
                    ViewerMessage::Edit(EditMessage::RevertAll),
                ))
                .push(menu_item(
                    fl!("menu-set-wallpaper"),
                    ViewerMessage::SetWallpaper,
                ))
                .push(menu_item(
                    fl!("menu-move-to-trash"),
                    ViewerMessage::MoveToTrash,
                ));
        } else {
            items = items.push(menu_item(
                fl!("menu-open-containing"),
                ViewerMessage::OpenContaining,
            ));
        }
        items = items.push(menu_item(
            fl!("menu-image-details"),
            ViewerMessage::Context(ContextMessage::ImageDetails),
        ));

        container(items)
            .padding(1)
            .style(|theme| {
                let cosmic = theme.cosmic();
                // force opaque because it is not a real popup.
                let component = &cosmic.background(false).component;
                container::Style {
                    icon_color: Some(component.on.into()),
                    text_color: Some(component.on.into()),
                    background: Some(Background::Color(component.base.into())),
                    border: Border {
                        radius: cosmic.radius_s().map(|x| x + 1.0).into(),
                        width: 1.0,
                        color: component.divider.into(),
                    },
                    ..Default::default()
                }
            })
            .width(Length::Fixed(240.0))
            .into()
    }

    fn popup_style(theme: &cosmic::Theme) -> container::Style {
        let cosmic = theme.cosmic();
        // force opaque because it is not a real popup.
        let component = &cosmic.background(false).component;
        container::Style {
            background: Some(Background::Color(component.base.into())),
            border: Border {
                radius: cosmic.radius_s().map(|x| x + 1.0).into(),
                width: 1.0,
                color: component.divider.into(),
            },
            ..Default::default()
        }
    }

    fn build_toolbar(&self) -> Element<'_, ViewerMessage> {
        match self.viewport.active_tool() {
            Some(ToolKind::Crop) => self.build_crop_toolbar(),
            Some(ToolKind::Annotate) => self.build_annotate_toolbar(),
            _ => self.build_default_toolbar(),
        }
    }

    // reason: zoom percent is rounded, non-negative, and well within u32 range.
    // reason: one builder call per toolbar item; the flat chain reads clearer unsplit.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::too_many_lines
    )]
    fn build_default_toolbar(&self) -> Element<'_, ViewerMessage> {
        // The toolbar measures its own fit and stacks only when the single row
        // overflows; force stacking only when the window is truly condensed.
        let mode = if self.core().is_condensed() {
            ToolbarMode::Compact
        } else {
            ToolbarMode::Full
        };

        let icon_btn = |name: &'static str,
                        tooltip: String,
                        msg: ViewerMessage|
         -> Element<'_, ViewerMessage> {
            button::icon(icon_cache_get(name))
                .tooltip(tooltip)
                .on_press(msg)
                .into()
        };

        let bounds = self.viewport.last_bounds().get();
        let viewport_size = Size::new(bounds.width, bounds.height);
        let zoom_pct = format!(
            "{}%",
            self.viewport.actual_percent(viewport_size).round() as u32
        );
        let can_edit = !self.is_archive_mode();

        responsive_toolbar(mode)
            .start_maybe(can_edit.then(|| {
                ToolbarItem::new(icon_btn(
                    "markup-symbolic",
                    fl!("toolbar-annotate"),
                    ViewerMessage::Edit(EditMessage::Annotate),
                ))
                .priority(ItemPriority::Essential)
            }))
            .start_maybe(can_edit.then(|| {
                ToolbarItem::new(icon_btn(
                    "image-crop-symbolic",
                    fl!("toolbar-crop"),
                    ViewerMessage::Edit(EditMessage::Crop),
                ))
                .priority(ItemPriority::Essential)
            }))
            .start_maybe(can_edit.then(|| {
                ToolbarItem::new(icon_btn(
                    "object-rotate-left-symbolic",
                    fl!("toolbar-rotate-left"),
                    ViewerMessage::Edit(EditMessage::RotateLeft),
                ))
                .priority(ItemPriority::Essential)
            }))
            .start_maybe(can_edit.then(|| {
                ToolbarItem::new(icon_btn(
                    "object-rotate-right-symbolic",
                    fl!("toolbar-rotate-right"),
                    ViewerMessage::Edit(EditMessage::RotateRight),
                ))
                .priority(ItemPriority::Essential)
            }))
            .center(
                // Zoom out / percentage / zoom in stay together as one atom so
                // the responsive toolbar never splits them across rows.
                ToolbarItem::new(
                    Row::new()
                        .push(icon_btn(
                            "zoom-out-symbolic",
                            fl!("toolbar-zoom-out"),
                            ViewerMessage::Canvas(CanvasMessage::ZoomOut),
                        ))
                        .push(text::body(zoom_pct))
                        .push(icon_btn(
                            "zoom-in-symbolic",
                            fl!("toolbar-zoom-in"),
                            ViewerMessage::Canvas(CanvasMessage::ZoomIn),
                        ))
                        .align_y(Alignment::Center)
                        .spacing(cosmic::theme::active().cosmic().spacing.space_xxs),
                )
                .priority(ItemPriority::Essential),
            )
            .end(
                ToolbarItem::new(icon_btn(
                    "view-actual-size-symbolic",
                    fl!("menu-actual-size"),
                    ViewerMessage::Canvas(CanvasMessage::ActualSize),
                ))
                .priority(ItemPriority::Essential),
            )
            .end(
                ToolbarItem::new(icon_btn(
                    "view-fit-symbolic",
                    fl!("menu-fit-to-view"),
                    ViewerMessage::Canvas(CanvasMessage::FitToView),
                ))
                .priority(ItemPriority::Essential),
            )
            .end(
                ToolbarItem::new(icon_btn(
                    "view-fullscreen-symbolic",
                    fl!("toolbar-fullscreen"),
                    ViewerMessage::Canvas(CanvasMessage::Fullscreen),
                ))
                .priority(ItemPriority::Essential),
            )
            .end_maybe((can_edit && self.has_unsaved_edits()).then(|| {
                ToolbarItem::new(
                    button::text(fl!("toolbar-save"))
                        .tooltip(fl!("toolbar-save"))
                        .on_press(ViewerMessage::Save),
                )
                .priority(ItemPriority::Essential)
            }))
            .end_maybe((can_edit && self.has_unsaved_edits()).then(|| {
                ToolbarItem::new(
                    button::icon(icon::from_name("document-save-as-symbolic"))
                        .tooltip(fl!("toolbar-save-as"))
                        .on_press(ViewerMessage::SaveAs),
                )
                .priority(ItemPriority::Essential)
            }))
            .view()
    }

    fn build_crop_ratio_selector(&self) -> Element<'_, ViewerMessage> {
        let trigger = button::custom(
            Row::new()
                .push(icon_cache_get("ratios-symbolic").icon().size(16))
                .push(icon_cache_get("pan-down-symbolic").icon().size(12))
                .align_y(Alignment::Center)
                .spacing(2),
        )
        .class(cosmic::theme::Button::Icon)
        .on_press(ViewerMessage::Edit(EditMessage::CropRatioPopupToggle));

        let mut pop = popover(trigger);

        if self.crop_ratio_popup {
            let is_portrait = self
                .viewport
                .image_size()
                .is_some_and(|size| size.height > size.width);

            let presets = CropRatio::presets();
            let mut list = Column::new().spacing(4);

            for ratio in presets {
                let label = ratio.label(is_portrait).to_string();
                let is_selected = *ratio == self.crop_ratio;
                let item = Row::new()
                    .push(container(text::body(label)).width(Length::Fixed(72.0)))
                    .push(if is_selected {
                        Element::from(icon(
                            icon::from_name("object-select-symbolic").size(16).into(),
                        ))
                    } else {
                        Element::from(Space::new().width(16))
                    })
                    .align_y(Alignment::Center)
                    .width(Length::Fixed(104.0))
                    .spacing(8);

                list = list
                    .push(
                        button::custom(item)
                            .class(theme::Button::Icon)
                            .width(Length::Fixed(104.0))
                            .on_press(ViewerMessage::Edit(EditMessage::CropRatio(*ratio))),
                    )
                    .width(Length::Shrink);
            }

            let popup = container(list).padding(8).style(|theme| {
                let cosmic = theme.cosmic();
                // force opaque because it is not a real popup.
                let component = &cosmic.background(false).component;
                container::Style {
                    icon_color: None,
                    text_color: None,
                    background: Some(Background::Color(component.base.into())),
                    border: Border {
                        radius: cosmic.radius_s().map(|x| x + 1.0).into(),
                        width: 1.0,
                        color: component.divider.into(),
                    },
                    ..Default::default()
                }
            });

            pop = pop
                .popup(popup)
                .position(popover::Position::Top)
                .on_close(ViewerMessage::Edit(EditMessage::CropRatioPopupToggle));
        }

        pop.into()
    }

    fn build_crop_toolbar(&self) -> Element<'_, ViewerMessage> {
        // The toolbar measures its own fit and stacks only when the single row
        // overflows; force stacking only when the window is truly condensed.
        let mode = if self.core().is_condensed() {
            ToolbarMode::Compact
        } else {
            ToolbarMode::Full
        };

        let icon_btn = |name: &'static str,
                        tooltip: String,
                        msg: ViewerMessage|
         -> Element<'_, ViewerMessage> {
            button::icon(icon_cache_get(name))
                .tooltip(tooltip)
                .on_press(msg)
                .into()
        };

        let can_undo = self.viewport.can_undo();
        let can_redo = self.viewport.can_redo();

        let undo_btn = button::icon(icon::from_name("edit-undo-symbolic"))
            .tooltip(fl!("menu-undo"))
            .on_press_maybe(can_undo.then(|| ViewerMessage::Edit(EditMessage::Undo)));

        let redo_btn = button::icon(icon::from_name("edit-redo-symbolic"))
            .tooltip(fl!("menu-redo"))
            .on_press_maybe(can_redo.then(|| ViewerMessage::Edit(EditMessage::Redo)));

        let zoom_pct = {
            let bounds = self.viewport.last_bounds().get();
            format!(
                "{:.0}%",
                self.viewport
                    .actual_percent(Size::new(bounds.width, bounds.height))
            )
        };

        responsive_toolbar(mode)
            .start(ToolbarItem::new(undo_btn))
            .start(ToolbarItem::new(redo_btn))
            .start(ToolbarItem::new(self.build_crop_ratio_selector()))
            .center(
                // Zoom out / percentage / zoom in stay together as one atom so
                // the responsive toolbar never splits them across rows.
                ToolbarItem::new(
                    Row::new()
                        .push(icon_btn(
                            "zoom-out-symbolic",
                            fl!("toolbar-zoom-out"),
                            ViewerMessage::Canvas(CanvasMessage::ZoomOut),
                        ))
                        .push(text::body(zoom_pct))
                        .push(icon_btn(
                            "zoom-in-symbolic",
                            fl!("toolbar-zoom-in"),
                            ViewerMessage::Canvas(CanvasMessage::ZoomIn),
                        ))
                        .align_y(Alignment::Center)
                        .spacing(cosmic::theme::active().cosmic().spacing.space_xxs),
                )
                .priority(ItemPriority::Essential),
            )
            .end(ToolbarItem::new(
                button::standard(fl!("toolbar-cancel"))
                    .on_press(ViewerMessage::Edit(EditMessage::CropCancel)),
            ))
            .end(ToolbarItem::new(
                button::icon(icon::from_name("object-select-symbolic"))
                    .tooltip(fl!("toolbar-apply"))
                    .on_press(ViewerMessage::Edit(EditMessage::CropApply)),
            ))
            .view()
    }

    // reason: single declarative widget tree; splitting would fragment the layout.
    #[allow(clippy::too_many_lines)]
    fn build_annotate_toolbar(&self) -> Element<'_, ViewerMessage> {
        let mode = if self.core().is_condensed() {
            ToolbarMode::Compact
        } else {
            ToolbarMode::Full
        };

        let icon_btn = |name: &'static str,
                        tooltip: String,
                        msg: ViewerMessage|
         -> button::IconButton<ViewerMessage> {
            button::icon(icon_cache_get(name))
                .tooltip(tooltip)
                .on_press(msg)
        };

        let can_undo = self.viewport.can_undo();
        let can_redo = self.viewport.can_redo();

        let undo_btn = button::icon(icon::from_name("edit-undo-symbolic"))
            .tooltip(fl!("menu-undo"))
            .on_press_maybe(can_undo.then(|| ViewerMessage::Edit(EditMessage::Undo)));

        let redo_btn = button::icon(icon::from_name("edit-redo-symbolic"))
            .tooltip(fl!("menu-redo"))
            .on_press_maybe(can_redo.then(|| ViewerMessage::Edit(EditMessage::Redo)));

        let mut toolbar = responsive_toolbar(mode)
            .start(ToolbarItem::new(undo_btn))
            .start(ToolbarItem::new(redo_btn))
            .start(ToolbarItem::new(
                divider::vertical::light().height(Length::Fixed(32.0)),
            ))
            .start(ToolbarItem::new(
                icon_btn(
                    "insert-text-symbolic",
                    fl!("text-tool"),
                    ViewerMessage::Edit(EditMessage::AnnotateTool(AnnotateTool::Text)),
                )
                .selected(self.annotate_tool == AnnotateTool::Text)
                .class(tool_toggle_class(self.annotate_tool == AnnotateTool::Text)),
            ))
            .start(ToolbarItem::new(
                icon_btn(
                    "insert-drawing-symbolic",
                    fl!("drawing-pen"),
                    ViewerMessage::Edit(EditMessage::AnnotateTool(AnnotateTool::draw_tools()[0])),
                )
                .selected(self.annotate_tool == AnnotateTool::draw_tools()[0])
                .class(tool_toggle_class(
                    self.annotate_tool == AnnotateTool::draw_tools()[0],
                )),
            ))
            .start(ToolbarItem::new(
                icon_btn(
                    "text-highlight-symbolic",
                    fl!("drawing-highlighter"),
                    ViewerMessage::Edit(EditMessage::AnnotateTool(AnnotateTool::Highlighter)),
                )
                .selected(self.annotate_tool == AnnotateTool::Highlighter)
                .class(tool_toggle_class(
                    self.annotate_tool == AnnotateTool::Highlighter,
                )),
            ))
            .start(ToolbarItem::new(self.build_shape_selector()).width_hint(120.0))
            .start_maybe({
                let has_movable =
                    self.viewport.operations().iter().any(|op| op.movable()) && !self.text_editing;
                let mut btn = button::icon(icon_cache_get("select-object-symbolic"))
                    .tooltip(fl!("toolbar-select"));
                if self.viewport.move_mode {
                    btn = btn.class(tool_toggle_class(self.viewport.move_mode));
                }
                let el = has_movable.then(|| {
                    let btn: Element<'_, ViewerMessage> = btn
                        .on_press(ViewerMessage::Edit(EditMessage::ToggleMoveMode))
                        .into();
                    ToolbarItem::new(btn)
                });
                el
            })
            .center(
                ToolbarItem::new(if matches!(self.annotate_tool, AnnotateTool::Text) {
                    self.build_text_format_dropdown()
                } else {
                    self.build_stroke_selector()
                })
                .width_hint(140.0),
            );

        let accent: Color = cosmic::theme::active().cosmic().accent_color().into();
        let swatch_size = 16.0;

        let colors = AnnotateColor::presets();
        for color in &colors {
            let c = *color;
            let is_selected = c == self.annotate_color;
            toolbar = toolbar.center(ToolbarItem::new(
                button::custom(
                    container(Space::new().width(swatch_size).height(swatch_size)).class(
                        cosmic::theme::Container::custom(move |_theme| container::Style {
                            background: Some(Background::Color(c.0)),
                            border: Border {
                                radius: (swatch_size / 2.0).into(),
                                width: if is_selected { 2.0 } else { 0.0 },
                                color: accent,
                            },
                            ..Default::default()
                        }),
                    ),
                )
                .padding(2)
                .class(cosmic::theme::Button::Icon)
                .on_press(ViewerMessage::Edit(EditMessage::AnnotateColor(c))),
            ));
        }

        // Custom color picker button
        let custom_color = self
            .color_picker
            .get_applied_color()
            .unwrap_or(Color::BLACK);
        let is_custom_selected = !colors.contains(&self.annotate_color);

        let inner: Element<'_, ViewerMessage> = if is_custom_selected {
            let filled = container(Space::new().width(swatch_size).height(swatch_size)).class(
                theme::Container::custom(move |_theme| container::Style {
                    background: Some(Background::Color(custom_color)),
                    border: Border {
                        radius: (swatch_size / 2.0).into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            );

            let dashed_accent = DashedBorder::circle(accent, 2.0).dash_pattern(3.0, 3.0);

            let border_layer = canvas(dashed_accent)
                .width(Length::Fixed(swatch_size))
                .height(Length::Fixed(swatch_size));

            stack!()
                .push(filled)
                .push(border_layer)
                .width(Length::Fixed(swatch_size))
                .height(Length::Fixed(swatch_size))
                .into()
        } else {
            let neutral: Color = theme::active().cosmic().palette.neutral_5.into();
            let dashed = DashedBorder::circle(neutral, 2.0).dash_pattern(3.0, 3.0);

            let canvas_bg = canvas(dashed)
                .width(Length::Fixed(swatch_size))
                .height(Length::Fixed(swatch_size));

            let add_icon = container(icon::from_name("list-add-symbolic").size(14).icon())
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill);

            stack!()
                .push(canvas_bg)
                .push(add_icon)
                .width(Length::Fixed(swatch_size))
                .height(Length::Fixed(swatch_size))
                .into()
        };

        let color_picker_btn = button::custom(inner)
            .padding(2)
            .class(theme::Button::Icon)
            .on_press(ViewerMessage::Edit(EditMessage::ColorPicker(
                ToggleColorPicker,
            )));

        let mut color_picker_popover = popover(color_picker_btn);
        if self.color_picker.get_is_active() {
            let picker = self
                .color_picker
                .builder(|u| ViewerMessage::Edit(EditMessage::ColorPicker(u)))
                .reset_label("Reset to default")
                .build("Recent colors", "Copy", "Copied!");

            let popup = container(picker)
                .padding([theme::active().cosmic().spacing.space_s, 0, 0, 0])
                .max_width(260.0)
                .style(|theme| {
                    let cosmic = theme.cosmic();
                    // force opaque because it is not a real popup.
                    let component = &cosmic.background(false).component;
                    container::Style {
                        background: Some(Background::Color(component.base.into())),
                        border: Border {
                            radius: cosmic.radius_s().map(|x| x + 1.0).into(),
                            width: 1.0,
                            color: component.divider.into(),
                        },
                        ..Default::default()
                    }
                });

            let popup = widget::mouse_area(popup).on_press(ViewerMessage::Cancelled);

            color_picker_popover = color_picker_popover
                .popup(popup)
                .position(popover::Position::Top)
                .on_close(ViewerMessage::Edit(EditMessage::ColorPicker(
                    ToggleColorPicker,
                )));
        }

        toolbar = toolbar.center(ToolbarItem::new(color_picker_popover));

        toolbar = toolbar.end(
            ToolbarItem::new(
                button::standard(fl!("toolbar-cancel"))
                    .on_press(ViewerMessage::Edit(EditMessage::AnnotateCancel)),
            )
            .width_hint(96.0),
        );

        toolbar = toolbar.end(ToolbarItem::new(
            button::icon(icon_cache_get("object-select-symbolic"))
                .tooltip(fl!("toolbar-apply"))
                .on_press(ViewerMessage::Edit(EditMessage::AnnotateApply)),
        ));

        toolbar.view()
    }

    fn flatten_image(&self) -> Option<DynamicImage> {
        if let Some(working) = self.viewport.working_image() {
            // `working_image` already has the geometric ops (rotate/crop) baked in by
            // `rebuild_working_image`/`CropApply`. Re-applying them here would double-crop or
            // double-rotate the saved file, so flatten only the overlay (annotation) ops on top.
            let mut image = working.clone();
            for op in self.viewport.operations() {
                if op.as_any().is::<RotateOperation>() || op.as_any().is::<CropOperation>() {
                    continue;
                }
                op.apply(&mut image);
            }
            Some(image)
        } else {
            // No baked working image (nothing edited): flatten every op onto the cached original.
            let current = self.nav.current()?;
            let mut image = self.cache.get_full(current)?.image;
            for op in self.viewport.operations() {
                op.apply(&mut image);
            }
            Some(image)
        }
    }

    fn build_shape_selector(&self) -> Element<'_, ViewerMessage> {
        let current_icon = self.selected_shape.icon_name();

        let mut trigger = button::custom(
            Row::new()
                .push(icon(icon_cache_get(current_icon)).size(16))
                .push(icon::from_name("pan-down-symbolic").size(12).icon())
                .align_y(Alignment::Center)
                .spacing(2),
        )
        .selected(self.annotate_tool.icon_name() == current_icon)
        .class(tool_toggle_class(
            self.annotate_tool.icon_name() == current_icon,
        ));

        if self.shape_popup {
            trigger = trigger.on_press(ViewerMessage::Edit(EditMessage::ShapePopupClose));
        } else {
            trigger = trigger.on_press(ViewerMessage::Edit(EditMessage::ShapePopupOpen));
        }

        let mut pop = popover(trigger);

        if self.shape_popup {
            let make_btn = |tool: AnnotateTool, label: String| -> Element<'_, ViewerMessage> {
                let is_selected = tool == self.selected_shape;
                let item = Row::new()
                    .push(icon(icon_cache_get(tool.icon_name())).size(16))
                    .push(text::body(label))
                    .push(if is_selected {
                        Element::from(icon::from_name("object-select-symbolic").size(16).icon())
                    } else {
                        Element::from(horizontal().width(16))
                    })
                    .align_y(Alignment::Center)
                    .spacing(8)
                    .width(Length::Shrink);

                button::custom(item)
                    .class(Button::Icon)
                    .width(Length::Shrink)
                    .on_press(ViewerMessage::Edit(EditMessage::AnnotateTool(tool)))
                    .into()
            };

            let list = Column::new()
                .push(make_btn(AnnotateTool::Rectangle, fl!("shapes-rectangle")))
                .push(make_btn(AnnotateTool::Block, fl!("shapes-block")))
                .push(make_btn(AnnotateTool::Ellipse, fl!("shapes-ellipse")))
                .push(make_btn(AnnotateTool::Arrow, fl!("shapes-arrow")))
                .push(make_btn(AnnotateTool::Line, fl!("shapes-line")))
                .push(make_btn(AnnotateTool::Star, fl!("shapes-star")))
                .push(make_btn(AnnotateTool::Polygon, fl!("shapes-polygon")))
                .spacing(2);

            let popup = container(list).padding(8).style(|theme| {
                let cosmic = theme.cosmic();
                // force opaque because it is not a real popup.
                let component = &cosmic.background(false).component;
                container::Style {
                    icon_color: None,
                    text_color: None,
                    background: Some(Background::Color(component.base.into())),
                    border: Border {
                        radius: cosmic.radius_s().map(|x| x + 1.0).into(),
                        width: 1.0,
                        color: component.divider.into(),
                    },
                    ..Default::default()
                }
            });

            pop = pop
                .popup(popup)
                .position(popover::Position::Top)
                .on_close(ViewerMessage::Edit(EditMessage::ShapePopupClose));
        }

        pop.into()
    }

    fn sync_text_format_models(&mut self) {
        let style_entities: Vec<_> = self.text_style_model.iter().collect();

        for entity in style_entities {
            let active = match self.text_style_model.data::<TextStyle>(entity).copied() {
                Some(TextStyle::Bold) => self.text_bold,
                Some(TextStyle::Italic) => self.text_italic,
                Some(TextStyle::Underline) => self.text_underline,
                None => continue,
            };

            if active && !self.text_style_model.is_active(entity) {
                self.text_style_model.activate(entity);
            } else if !active && self.text_style_model.is_active(entity) {
                self.text_style_model.deactivate(entity);
            }
        }

        let align_entity = self.text_align_model.iter().find(|&entity| {
            self.text_align_model.data::<Horizontal>(entity).copied() == Some(self.text_alignment)
        });

        if let Some(entity) = align_entity {
            self.text_align_model.activate(entity);
        }
    }

    // reason: single declarative widget tree; splitting would fragment the layout.
    #[allow(clippy::too_many_lines)]
    fn build_text_format_dropdown(&self) -> Element<'_, ViewerMessage> {
        let trigger = button::custom(
            Row::new()
                .push(text("Aa"))
                .push(icon_cache_get("pan-down-symbolic").icon().size(12))
                .align_y(Alignment::Center)
                .spacing(2)
                .height(Length::Fixed(16.0)),
        )
        .class(theme::Button::Icon)
        .on_press(ViewerMessage::Edit(EditMessage::ToggleTextFormatMenu));

        let mut format_popover = popover(trigger);

        if self.show_text_format_menu {
            // presets are exact integer-valued floats; match the active size to one.
            let font_size_selected = FONT_SIZE_PRESETS_PT
                .iter()
                .position(|pt| (pt_to_px(*pt) - self.text_font_size).abs() < 0.01);

            let font_row = Row::new()
                .push(dropdown(&self.font_families, self.text_font_index, |idx| {
                    ViewerMessage::Edit(EditMessage::TextFontFamily(idx))
                }))
                .push(dropdown(&FONT_SIZE_LABELS, font_size_selected, |idx| {
                    ViewerMessage::Edit(EditMessage::TextFontSize(idx))
                }))
                .align_y(Alignment::Center)
                .spacing(4);

            let style_row = segmented_control::horizontal(&self.text_style_model)
                .on_activate(|entity| ViewerMessage::Edit(EditMessage::TextStyleActivated(entity)));
            let align_row = segmented_control::horizontal(&self.text_align_model)
                .on_activate(|entity| ViewerMessage::Edit(EditMessage::TextAlignActivated(entity)));

            let popup = container(
                Column::new()
                    .push(font_row)
                    .push(style_row)
                    .push(align_row)
                    .spacing(6)
                    .padding(8),
            )
            .style(Self::popup_style)
            .width(Length::Shrink);

            let popup = mouse_area(popup).on_press(ViewerMessage::Cancelled);

            format_popover = format_popover
                .popup(popup)
                .position(popover::Position::Top)
                .on_close(ViewerMessage::Edit(EditMessage::ToggleTextFormatMenu));
        }

        format_popover.into()
    }

    fn build_stroke_selector(&self) -> Element<'_, ViewerMessage> {
        let trigger = button::custom(
            Row::new()
                .push(icon_cache_get("stroke-width-symbolic").icon().size(16))
                .push(icon_cache_get("pan-down-symbolic").icon().size(12))
                .align_y(Alignment::Center)
                .spacing(2),
        )
        .class(cosmic::theme::Button::Icon)
        .on_press(ViewerMessage::Edit(EditMessage::StrokePopupToggle));

        let mut pop = popover(trigger);

        if self.stroke_popup {
            let (labels, sizes, current) = if self.annotate_tool == AnnotateTool::Highlighter {
                (
                    &[
                        "2px", "4px", "6px", "8px", "10px", "12px", "16px", "24px", "32px",
                    ][..],
                    &[2_f32, 4., 6., 8., 10., 12., 16., 24., 32.][..],
                    self.annotate_stroke_size,
                )
            } else {
                (
                    &[
                        "2px", "4px", "6px", "8px", "10px", "12px", "16px", "24px", "32px",
                    ][..],
                    &[2_f32, 4., 6., 8., 10., 12., 16., 24., 32.][..],
                    self.annotate_stroke_size,
                )
            };

            let mut list = Column::new().spacing(4);
            for (label, &size) in labels.iter().zip(sizes.iter()) {
                // presets are exact integer-valued floats; match the active size.
                let is_selected = (size - current).abs() < f32::EPSILON;
                let item: Element<'_, ViewerMessage> = Row::new()
                    .push(text::body(*label))
                    .push(if is_selected {
                        Element::from(icon::from_name("object-select-symbolic").size(16).icon())
                    } else {
                        Element::from(Space::new().width(16))
                    })
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .into();

                // `size` is drawn from `sizes`, so a matching preset always exists.
                let idx = sizes
                    .iter()
                    .position(|s| (*s - size).abs() < f32::EPSILON)
                    .expect("iterated size is one of the presets");
                list = list.push(
                    button::custom(item)
                        .width(Length::Fill)
                        .class(cosmic::theme::Button::Icon)
                        .on_press(ViewerMessage::Edit(EditMessage::AnnotateStroke(idx))),
                );
            }

            let popup = container(list)
                .padding(8)
                .width(Length::Fixed(100.0))
                .style(|theme| {
                    let cosmic = theme.cosmic();
                    // force opaque because it is not a real popup.
                    let component = &cosmic.background(false).component;
                    container::Style {
                        icon_color: None,
                        text_color: None,
                        background: Some(Background::Color(component.base.into())),
                        border: Border {
                            radius: cosmic.radius_s().map(|x| x + 1.0).into(),
                            width: 1.0,
                            color: component.divider.into(),
                        },
                        ..Default::default()
                    }
                });

            pop = pop
                .popup(popup)
                .position(popover::Position::Top)
                .on_close(ViewerMessage::Edit(EditMessage::StrokePopupToggle));
        }

        pop.into()
    }
    /// Multiply the current zoom by `factor`, preserving the fit/crop floor, the 500% ceiling,
    /// and the snap-through-100% behavior the wheel zoom relied on.
    fn zoom_by(&mut self, factor: f32) {
        let bounds = self.viewport.last_bounds().get();
        let viewport = Size::new(bounds.width, bounds.height);
        let before = self.viewport.actual_percent(viewport);
        let old_zoom = self.viewport.zoom();
        let floor = if self.viewport.active_tool() == Some(ToolKind::Crop) {
            1.0
        } else {
            0.1
        };
        let new_zoom = (old_zoom * factor).clamp(floor, 5.0);

        if let Some(size) = self.viewport.image_size()
            && let Some(preview) = self.viewport.preview_mut()
        {
            preview.on_zoom_changed(old_zoom, new_zoom, size);
        }

        self.viewport.set_zoom(new_zoom);

        let after = self.viewport.actual_percent(viewport);

        if (before < 99.9 && after > 100.0) || (before > 100.1 && after < 100.0) {
            self.viewport.set_actual_percent(100.0, viewport);
        }

        // Cap zoom in at 500%
        if factor > 1.0 && self.viewport.actual_percent(viewport) > 500.0 {
            self.viewport.set_actual_percent(500.0, viewport);
        }
    }

    fn settings(&self) -> Element<'_, ViewerMessage> {
        let app_theme_selected = match self.config.app_theme {
            AppTheme::Dark => 1,
            AppTheme::Light => 2,
            AppTheme::System => 0,
        };
        let appearance = widget::settings::section().title(fl!("appearance")).add(
            widget::settings::item::builder(fl!("theme")).control(widget::dropdown(
                &self.app_themes,
                Some(app_theme_selected),
                move |index| {
                    ViewerMessage::AppTheme(match index {
                        1 => AppTheme::Dark,
                        2 => AppTheme::Light,
                        _ => AppTheme::System,
                    })
                },
            )),
        );

        widget::settings::view_column(vec![appearance.into()]).into()
    }
}

impl Application for CosmicViewer {
    const APP_ID: &'static str = "com.system76.CosmicViewer";

    type Executor = cosmic::executor::Default;
    type Flags = Option<PathBuf>;
    type Message = ViewerMessage;

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    #[allow(clippy::too_many_lines)]
    fn init(mut core: Core, flags: Self::Flags) -> (Self, Task<Action<Self::Message>>) {
        let mut tasks = Vec::new();

        let config = viewer_config::config()
            .ok()
            .as_ref()
            .and_then(|h| ViewerConfig::get_entry(h).ok())
            .unwrap_or_default();

        let scroll_id = Id::unique();

        let families = load_font_families();
        let default_family = match cosmic::font::default().family {
            font::Family::Name(name) => name,
            _ => "Sans",
        };
        let font_index = families.iter().position(|&fam| fam == default_family);

        let initial_color = config
            .last_color
            .map(|c| Color::from_rgba(c[0], c[1], c[2], c[3]));
        let app_themes = vec![fl!("match-desktop"), fl!("dark"), fl!("light")];
        core.nav_bar_set_toggled(true);
        core.set_show_context(false);
        let mut viewer = Self {
            core,
            cur_scroll: None,
            hovered_item: None,
            key_binds: key_binds::init_keybinds(),
            config,
            app_themes,
            nav: NavState::new(),
            archive: None,
            archive_files: Vec::new(),
            folder_list_dir: None,
            folder_entries: Vec::new(),
            selected_folder: None,
            folder_list_generation: 0,
            folder_open_generation: 0,
            archive_cover_unavailable: HashSet::new(),
            archive_opening: false,
            archive_generation: 0,
            archive_nav_bar_was_active: None,
            nav_auto_visible: false,
            pointer_position: None,
            nav_bar_model: nav_bar::Model::default(),
            cache: ImageCache::with_defaults(),
            nav_handles: Vec::new(),
            scroll_id,
            last_wheel_page: None,
            last_keyboard_page: None,
            page_turn_delay_ms: 10,
            slideshow_active: false,
            viewport: ViewportManager::default(),
            context_page: None,
            context_menu_position: None,
            annotate_tool: AnnotateTool::default(),
            annotate_color: initial_color.map(AnnotateColor).unwrap_or_default(),
            annotate_stroke_size: 2.,
            crop_ratio: CropRatio::Custom,
            crop_ratio_popup: false,
            text_editing: false,
            move_target: None,
            move_start: None,
            font_families: load_font_families(),
            shape_popup: false,
            stroke_popup: false,
            color_picker: cosmic::widget::ColorPickerModel::new(
                "Hex",
                "RGB",
                None,
                initial_color.or(Some(Color::BLACK)),
            )
            .width(Length::Fixed(248.0))
            .height(Length::Fixed(148.0)),
            has_custom_color: false,
            selected_shape: AnnotateTool::Rectangle,
            text_font_family: default_family,
            text_font_index: font_index,
            text_font_size: pt_to_px(24.0),
            text_bold: false,
            text_italic: false,
            text_underline: false,
            text_alignment: Horizontal::Left,
            text_style_model: segmented_button::Model::builder()
                .insert(|btn| {
                    btn.icon(icon_cache_get("format-text-bold-symbolic").icon())
                        .data(TextStyle::Bold)
                })
                .insert(|btn| {
                    btn.icon(icon_cache_get("format-text-italic-symbolic").icon())
                        .data(TextStyle::Italic)
                })
                .insert(|btn| {
                    btn.icon(icon_cache_get("format-text-underline-symbolic").icon())
                        .data(TextStyle::Underline)
                })
                .build(),
            text_align_model: segmented_button::Model::builder()
                .insert(|btn| {
                    btn.icon(icon::from_name("format-justify-left-symbolic").icon())
                        .data(Horizontal::Left)
                        .activate()
                })
                .insert(|btn| {
                    btn.icon(icon::from_name("format-justify-center-symbolic").icon())
                        .data(Horizontal::Center)
                })
                .insert(|btn| {
                    btn.icon(icon::from_name("format-justify-right-symbolic").icon())
                        .data(Horizontal::Right)
                })
                .build(),
            show_text_format_menu: false,
            window_width: Some(0.0),
            window_height: None,
            is_fullscreen: false,
            saved_nav_toggled: false,
            wallpaper_dialog: None,
            delete_dialog: None,
            unsaved_dialog: None,
            available_outputs: Vec::new(),
            watcher_rescan_pending: false,
            was_narrow: false,
            toasts: Toasts::new(ViewerMessage::CloseToast),
            about: About::default()
                .name(fl!("app-name"))
                .icon(icon::from_name(Self::APP_ID))
                .version(env!("CARGO_PKG_VERSION"))
                .author("Bryan Hyland and System76")
                .comments(fl!("app-description"))
                .license("GPL-3.0-only")
                .developers([("System76", "info@system76.com")])
                .links([
                    (fl!("repository"), "https://github.com/pop-os/cosmic-viewer"),
                    (
                        fl!("support"),
                        "https://github.com/pop-os/cosmic-viewer/issues",
                    ),
                ]),
        };

        if let Some(path) = flags {
            tasks.push(viewer.open_path(path));
        }
        let theme = viewer.config.app_theme.theme();

        tasks.push(viewer.core.maximize(None, true));
        tasks.push(cosmic::command::set_theme(theme));

        (viewer, Task::batch(tasks))
    }

    fn header_start(&self) -> Vec<Element<'_, Self::Message>> {
        let has_image = self.viewport.image().is_some();

        vec![menu_bar(
            &self.core,
            &self.key_binds,
            self.viewport.can_undo(),
            self.viewport.can_redo(),
            has_image,
            self.is_archive_mode(),
            self.archive.is_some() || (!self.is_archive_mode() && has_image),
        )]
    }

    fn context_drawer(&self) -> Option<context_drawer::ContextDrawer<'_, Self::Message>> {
        if !self.has_sidebar_content() {
            return None;
        }
        let page = self.context_page?;
        let content = match page {
            ContextMessage::ImageDetails => self.image_details_page(),
            ContextMessage::About => {
                return Some(context_drawer::about(
                    &self.about,
                    |s| Self::Message::LaunchUrl(s.to_string()),
                    Self::Message::Context(ContextMessage::About),
                ));
            }
            ContextMessage::Settings => {
                let content = self.settings();
                return Some(
                    context_drawer::context_drawer(content, ViewerMessage::Context(page))
                        .title(fl!("settings"))
                        .into(),
                );
            }
        };

        let drawer = context_drawer::context_drawer(content, ViewerMessage::Context(page))
            .title(fl!("menu-image-details"));
        Some(drawer)
    }

    fn nav_model(&self) -> Option<&nav_bar::Model> {
        Some(&self.nav_bar_model)
    }

    // reason: thumbnail size is a small in-range pixel count; exact as f32.
    #[allow(clippy::cast_precision_loss)]
    fn nav_bar(&self) -> Option<Element<'_, Action<Self::Message>>> {
        if !self.has_sidebar_content() || !self.core().nav_bar_active() {
            return None;
        }

        if let Some(archive) = &self.archive {
            let current_path = archive.catalog.path();
            let entries = self
                .archive_files
                .iter()
                .enumerate()
                .map(|(index, (path, size))| -> Element<'_, Action<ViewerMessage>> {
                    let selected = path.file_name() == current_path.file_name();
                    let cover = self.cache.get_thumbnail(path).unwrap_or_else(|| {
                        Handle::from_rgba(1, 1, vec![0, 0, 0, 0])
                    });
                    let cover_size = self.config.thumbnail_size.pixels().clamp(1, 96) as f32;
                    let content = Row::new()
                        .push(
                            container(
                                widget::image(cover)
                                    .content_fit(cosmic::iced::ContentFit::Cover)
                                    .width(Length::Fill)
                                    .height(Length::Fill),
                            )
                            .width(Length::Fixed(cover_size))
                            .height(Length::Fixed(cover_size))
                            .align_x(Horizontal::Center)
                            .align_y(Vertical::Center),
                        )
                        .push(
                            container(text(archive_list_label(path, *size)))
                                .width(Length::Fill)
                                .padding([0.0, 10.0])
                                .align_y(Vertical::Center),
                        );
                    let item = container(content)
                        .width(Length::Fill)
                        .padding([7.0, 10.0])
                        .style(move |_| container::Style {
                            background: Some(Background::Color(if selected {
                                Color::from_rgb(0.20, 0.32, 0.48)
                            } else {
                                Color::from_rgb(0.10, 0.10, 0.10)
                            })),
                            text_color: Some(Color::WHITE),
                            ..Default::default()
                        });
                    let item =
                        mouse_area(item).on_press(Action::App(ViewerMessage::Open(path.clone())));
                    sensor(item)
                        .on_show(move |_| Action::App(ViewerMessage::ArchiveCoverShow(index)))
                        .into()
                })
                .fold(Column::new(), |column, item| column.push(item));
            let content = scrollable(entries)
                .height(Length::Fill)
                .id(self.scroll_id.clone())
                .on_scroll(|viewport| Action::App(ViewerMessage::NavScroll(viewport)));

            let archive_panel = container(content)
                .width(Length::Fixed(self.archive_panel_width()))
                .height(Length::Fill)
                .style(|_| container::Style {
                    background: Some(Background::Color(Color::from_rgb(0.08, 0.08, 0.08))),
                    text_color: Some(Color::WHITE),
                    ..Default::default()
                });
            return Some(
                Row::new()
                    .push(self.folder_sidebar())
                    .push(archive_panel)
                    .height(Length::Fill)
                    .into(),
            );
        }

        if self.is_archive_mode() {
            return Some(
                Row::new()
                    .push(self.folder_sidebar())
                    .push(
                        container(Space::new().width(Length::Fixed(self.archive_panel_width())))
                            .height(Length::Fill),
                    )
                    .height(Length::Fill)
                    .into(),
            );
        }

        let thumbnail_size = self.config.thumbnail_size.pixels();
        let t = theme::active();
        let t = t.cosmic();
        let space_xxs = f32::from(t.spacing.space_xxs);
        let space_s = f32::from(t.spacing.space_s);
        let panel_width = self.image_sidebar_panel_width();

        let active = self.nav.index().unwrap_or(0);

        let items = self
            .nav
            .images()
            .iter()
            .enumerate()
            .map(|(img, p)| {
                let handle = self
                    .nav_handles
                    .get(img)
                    .and_then(std::clone::Clone::clone)
                    .unwrap_or_else(|| Handle::from_rgba(1, 1, vec![0, 0, 0, 0]));

                let mut btn = container(
                    button::image(handle)
                        .selected(img == active)
                        .height(Length::Fill)
                        .width(Length::Fill)
                        .id(Id::new(format!("img-{}-{img}", p.to_string_lossy())))
                        .on_press(Action::App(ViewerMessage::Nav(NavMessage::GridActivate(
                            img,
                        )))),
                )
                .width(thumbnail_size as f32)
                .height(thumbnail_size as f32)
                .align_x(Horizontal::Center)
                .align_y(Vertical::Center);

                if self.hovered_item.is_some_and(|h| h == img) {
                    btn = btn.style(|theme| {
                        let cosmic = theme.cosmic();

                        let component = &cosmic.list_button;
                        container::Style {
                            icon_color: Some(component.on.into()),
                            text_color: Some(component.on.into()),
                            background: Some(Background::Color(
                                cosmic.primary(theme.transparent).component.hover.into(),
                            )),
                            border: Border {
                                radius: cosmic.radius_s().map(|x| x + 1.0).into(),
                                width: 0.0,
                                color: Color::TRANSPARENT,
                            },
                            ..Default::default()
                        }
                    })
                }
                let btn = mouse_area(btn)
                    .on_enter(cosmic::Action::App(ViewerMessage::HoverItem(Some(img))))
                    .on_exit(cosmic::Action::App(ViewerMessage::HoverItem(None)))
                    .on_press(Action::App(ViewerMessage::Nav(NavMessage::GridActivate(
                        img,
                    ))));

                sensor(btn)
                    .on_show(move |_| {
                        Action::App(ViewerMessage::Nav(NavMessage::NavThumbnailShow(img)))
                    })
                    .on_hide(Action::App(ViewerMessage::Nav(
                        NavMessage::NavThumbnailHide(img),
                    )))
                    .into()
            })
            .collect::<Vec<Element<'_, Action<ViewerMessage>>>>();

        let nav_grid = container(
            grid(items)
                .spacing(space_s)
                .columns(1)
                .height(Length::Shrink),
        )
        .padding([0., space_xxs, 0., 0.]);

        let scrollable = scrollable(container(nav_grid).padding(space_xxs))
            .on_scroll(|v| Action::App(ViewerMessage::NavScroll(v)))
            .id(self.scroll_id.clone());

        let nav_width = if self.is_narrow() {
            // Narrow mode: overlay the view, filling window width minus a space_xxs gutter.
            self.window_width.map_or(Length::Fill, |w| {
                Length::Fixed((w - space_xxs - self.folder_sidebar_width()).max(0.0))
            })
        } else {
            Length::Fixed(panel_width)
        };

        Some(
            Row::new()
                .push(self.folder_sidebar())
                .push(
                    container(scrollable)
                        .width(nav_width)
                        .height(Length::Fill)
                        .class(theme::Container::custom(nav_bar::nav_bar_style)),
                )
                .height(Length::Fill)
                .into(),
        )
    }

    // reason: top-level declarative view tree; splitting would fragment the layout.
    #[allow(clippy::too_many_lines)]
    fn view(&self) -> Element<'_, Self::Message> {
        let has_image = self.viewport.image().is_some();

        let content: Element<'_, Self::Message> = if has_image {
            let canvas = self.viewport.element().map(ViewerMessage::Canvas);

            if let Some(archive) = &self.archive {
                if let Some(entry) = archive.catalog.entries().get(archive.index) {
                    let filename = archive
                        .catalog
                        .path()
                        .file_name()
                        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
                    let position = archive.index + 1;
                    let label = format!(
//                        "{filename} / {} — {position}/{}",
                        "{position} / {}   {filename} / {}",                        
                        archive.catalog.entries().len(),
                        entry.name,                        
                    );
                    let badge =
                        container(text::caption(label))
                            .padding(8)
                            .style(|_| container::Style {
                                background: Some(Background::Color(Color::from_rgba(
                                    0.0, 0.0, 0.0, 0.65,
                                ))),
                                text_color: Some(Color::WHITE),
                                ..Default::default()
                            });
                    stack![
                        canvas,
                        container(badge)
                            .width(Length::Fill)
                            .height(Length::Fill)
                            .align_x(Horizontal::Left)
                            .align_y(Vertical::Bottom)
                            .padding([0, 0, 2, 2]),
                    ]
                    .into()
                } else {
                    canvas
                }
            } else if let Some(path) = self.nav.current() {
                let position = self.selected_index().map_or(0, |idx| idx + 1);
                let folder = path
                    .parent()
                    .and_then(Path::file_name)
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
                let filename = path
                    .file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned());

                let resolution = self.viewport.image_size().map_or_else(String::new, |size| {
                    format!("{:.0} × {:.0}", size.width, size.height)
                });

                let label = format!(
                    "{position} / {}   {folder} / {filename}   {resolution}",
                    self.image_total(),
                );

                let badge =
                    container(text::caption(label))
                        .padding(8)
                        .style(|_| container::Style {
                            background: Some(Background::Color(Color::from_rgba(
                                0.0, 0.0, 0.0, 0.65,
                            ))),
                            text_color: Some(Color::WHITE),
                            ..Default::default()
                        });

                // Make just the badge clickable, not the full-size overlay.
                let badge = mouse_area(badge).on_press(ViewerMessage::OpenContaining);

                stack![
                    canvas,
                    container(badge)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .align_x(Horizontal::Left)
                        .align_y(Vertical::Bottom)
                        .padding([0, 0, 2, 2]),
                ]
                .into()
            } else {
                canvas
            }
        } else {
            let spacing = cosmic::theme::active().cosmic().spacing;
            let welcome_card = container(
                Column::new()
                    .push(text::title3(fl!("empty-state-title")))
                    .push(text::body(fl!("empty-state-open-prompt")))
                    .push(text::title4(fl!("empty-state-image-types")))
                    .push(text::body(viewer_core::nav::EXTENSIONS.join(", ")))
                    .push(text::title4(fl!("empty-state-archive-types")))
                    .push(text::body("ZIP, RAR"))
                    .push(text::title4(fl!("empty-state-shortcuts-title")))
                    .push(text::body(fl!("empty-state-shortcut-fullscreen")))
                    .push(text::body(fl!("empty-state-shortcut-zoom")))
                    .push(text::body(fl!("empty-state-shortcut-jump")))
                    .push(text::body(
                        "[A] Slideshow mode toggle [Q][W] Adjust slideshow speed",
                    ))
                    .spacing(spacing.space_s),
            )
            .padding(spacing.space_l)
            .width(Length::Fill)
            .max_width(640.0)
            .class(cosmic::theme::Container::Card);

            mouse_area(
                container(welcome_card)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill),
            )
            .on_press(ViewerMessage::OpenFileDialog)
            .into()
        };

        let spacing = cosmic::theme::active().cosmic().spacing;

        let nav_collapsed = self.is_archive_mode() || !self.core().nav_bar_active();
        let cur_idx = self.selected_index().unwrap_or(0);

        let image_area: Element<'_, Self::Message> = if nav_collapsed && has_image {
            let has_prev = cur_idx > 0;
            let has_next = cur_idx + 1 < self.image_total();

            let nav_btn = |icon_name: &'static str,
                           msg: ViewerMessage,
                           enabled: bool|
             -> Element<'_, Self::Message> {
                let mut btn = button::icon(icon::from_name(icon_name).size(24))
                    .class(cosmic::theme::Button::Icon);
                if enabled {
                    btn = btn.on_press(msg);
                }
                container(btn).center_y(Length::Fill).into()
            };

            Row::new()
                .push(nav_btn(
                    "go-previous-symbolic",
                    ViewerMessage::Nav(NavMessage::GridActivate(cur_idx.saturating_sub(1))),
                    has_prev,
                ))
                .push(container(content).width(Length::Fill).height(Length::Fill))
                .push(nav_btn(
                    "go-next-symbolic",
                    ViewerMessage::Nav(NavMessage::GridActivate(
                        (cur_idx + 1).min(self.image_total().saturating_sub(1)),
                    )),
                    has_next,
                ))
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
        } else {
            container(content)
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
        };

        let main = Column::new()
            .push(image_area)
            .push_maybe((has_image && !self.is_fullscreen).then(|| {
                container(self.build_toolbar())
                    .center_x(Length::Fill)
                    .padding([spacing.space_xxs, 0, spacing.space_xxs, 0])
            }))
            .width(Length::Fill)
            .height(Length::Fill);

        let mut pop = widget::popover(main);
        if let Some(point) = self.context_menu_position
            && self.wallpaper_dialog.is_none()
            && self.delete_dialog.is_none()
        {
            pop = pop
                .popup(self.build_context_menu_element())
                .position(widget::popover::Position::Point(point))
                .on_close(ViewerMessage::Canvas(CanvasMessage::ContextMenu(None)));
        }

        let view: Element<'_, Self::Message> = pop.into();

        if let Some(ref path) = self.wallpaper_dialog {
            let path = path.clone();
            let spacing = cosmic::theme::active().cosmic().spacing;

            let mut btn_col = Column::new().spacing(spacing.space_s);
            btn_col = btn_col.push(button::standard(fl!("wallpaper-all-displays")).on_press(
                ViewerMessage::SetWallpaperOn(path.clone(), crate::message::WallpaperTarget::All),
            ));
            for output in &self.available_outputs {
                btn_col = btn_col.push(button::standard(output.clone()).on_press(
                    ViewerMessage::SetWallpaperOn(
                        path.clone(),
                        crate::message::WallpaperTarget::Output(output.clone()),
                    ),
                ));
            }

            let dialog: Element<'_, Self::Message> = container(
                container(
                    Column::new()
                        .push(text::title4(fl!("wallpaper-dialog-title")))
                        .push(btn_col)
                        .push(
                            button::text(fl!("wallpaper-cancel"))
                                .on_press(ViewerMessage::CloseWallpaperDialog),
                        )
                        .spacing(spacing.space_s)
                        .align_x(Alignment::Center),
                )
                .padding(spacing.space_m)
                .class(cosmic::theme::Container::Dialog(true)),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into();

            let backdrop = cosmic::widget::mouse_area(
                container(Space::new().width(Length::Fill).height(Length::Fill))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .class(cosmic::theme::Container::Transparent),
            )
            .on_press(ViewerMessage::CloseWallpaperDialog);

            return toaster(&self.toasts, stack![view, backdrop, dialog]);
        }

        toaster(&self.toasts, view)
    }

    fn dialog(&self) -> Option<Element<'_, Self::Message>> {
        if self.unsaved_dialog.is_some() {
            let mut row = widget::row::with_capacity(3).align_y(Alignment::Center);
            row = row.push(widget::text(
                self.nav
                    .current()
                    .and_then(|d| Some(d.file_name()?.to_string_lossy().to_string()))
                    .unwrap_or_default(),
            ));
            row = row.push(widget::space::horizontal());
            row = row.push(
                widget::button::standard(fl!("unsaved-save-as"))
                    .on_press(ViewerMessage::Unsaved(UnsavedChoice::SaveAs)),
            );
            let save_button = widget::button::suggested(fl!("unsaved-save"))
                .on_press(ViewerMessage::Unsaved(UnsavedChoice::Save));
            let discard_button = widget::button::destructive(fl!("unsaved-discard"))
                .on_press(ViewerMessage::Unsaved(UnsavedChoice::Discard));
            let cancel_button = widget::button::text(fl!("unsaved-cancel"))
                .on_press(ViewerMessage::Unsaved(UnsavedChoice::Cancel));
            let dialog = widget::dialog()
                .title(fl!("unsaved-dialog-title"))
                .body(fl!("unsaved-dialog-body"))
                .icon(icon::from_name("dialog-warning-symbolic").size(64))
                .control(row)
                .primary_action(save_button)
                .secondary_action(discard_button)
                .tertiary_action(cancel_button);
            return Some(dialog.into());
        }
        None
    }
    // reason: central message dispatch; one match arm per variant, kept colocated.
    #[allow(clippy::too_many_lines)]
    fn update(&mut self, message: Self::Message) -> Task<Action<Self::Message>> {
        if self.is_archive_mode()
            && matches!(
                &message,
                ViewerMessage::CopyToClipboard
                    | ViewerMessage::CopyFilePath
                    | ViewerMessage::Save
                    | ViewerMessage::SaveAs
                    | ViewerMessage::SavedAs(_)
                    | ViewerMessage::SetWallpaper
                    | ViewerMessage::SetWallpaperOn(_, _)
                    | ViewerMessage::WatcherEvent(_)
                    | ViewerMessage::WatcherRescan
                    | ViewerMessage::Edit(_)
            )
        {
            self.context_menu_position = None;
            return Task::none();
        }

        // Helper for updating config values efficiently
        macro_rules! config_set {
            ($name: ident, $value: expr) => {
                match viewer_config::config() {
                    Ok(config_handler) => {
                        if let Err(err) =
                            paste::paste! { self.config.[<set_ $name>](&config_handler, $value) }
                        {
                            tracing::warn!(
                                "failed to save config {:?}: {}",
                                stringify!($name),
                                err
                            );
                        }
                    }
                    Err(err) => {
                        self.config.$name = $value;
                        tracing::warn!(
                            "failed to save config {:?}: no config handler - {err:?}",
                            stringify!($name)
                        );
                    }
                }
            };
        }
        let mut tasks = vec![];

        match message {
            ViewerMessage::AppTheme(app_theme) => {
                config_set!(app_theme, app_theme);
                let theme = self.config.app_theme.theme();

                return cosmic::command::set_theme(theme);
            }
            ViewerMessage::Copy => {
                self.context_menu_position = None;
            }
            ViewerMessage::CopyToClipboard => {
                self.context_menu_position = None;
                if let Some(path) = self.nav.current().cloned()
                    && let Some(mime) = path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .and_then(image_mime_type)
                    && let Ok(data) = std::fs::read(&path)
                {
                    return clipboard::write_data(ClipboardImage {
                        data,
                        mime: mime.to_string(),
                    });
                }
            }
            ViewerMessage::CopyFilePath => {
                self.context_menu_position = None;
                if let Some(path) = self.nav.current() {
                    return cosmic::iced::clipboard::write(path.display().to_string());
                }
            }
            // No-op messages: reserved menu actions with no current behavior.
            ViewerMessage::Cut | ViewerMessage::Paste | ViewerMessage::Cancelled => {}
            ViewerMessage::OpenFileDialog => {
                if self.guard_unsaved(ViewerMessage::OpenFileDialog) {
                    return Task::none();
                }
                return future(async move {
                    let all_images = viewer_core::nav::EXTENSIONS.iter().fold(
                        FileFilter::new("All"),
                        |filter, extension| {
                            filter
                                .extension(*extension)
                                .extension(extension.to_ascii_uppercase())
                        },
                    );
                    let dialog = file_chooser::open::Dialog::new()
                        .title("Open Image")
                        .filter(
                            all_images
                                .extension("zip")
                                .extension("ZIP")
                                .extension("rar")
                                .extension("RAR"),
                        )
                        .filter(
                            FileFilter::new("JPEG")
                                .extension("jpg")
                                .extension("jpeg")
                                .extension("JPEG")
                                .extension("JPG"),
                        )
                        .filter(FileFilter::new("png").extension("png").extension("PNG"))
                        .filter(FileFilter::new("gif").extension("gif").extension("GIF"))
                        .filter(FileFilter::new("webp").extension("webp").extension("WEBP"))
                        .filter(FileFilter::new("bmp").extension("bmp").extension("BMP"))
                        .filter(
                            FileFilter::new("tiff")
                                .extension("tiff")
                                .extension("tif")
                                .extension("TIFF")
                                .extension("TIF"),
                        )
                        .filter(FileFilter::new("avif").extension("avif").extension("AVIF"))
                        .filter(FileFilter::new("ico").extension("ico").extension("ICO"))
                        .filter(FileFilter::new("hdr").extension("hdr").extension("HDR"));

                    match dialog.open_file().await {
                        Ok(response) => response.url().to_file_path().map_or_else(
                            |()| Action::App(ViewerMessage::Cancelled),
                            |path| Action::App(ViewerMessage::Open(path)),
                        ),
                        Err(file_chooser::Error::Cancelled) => {
                            Action::App(ViewerMessage::Cancelled)
                        }
                        Err(e) => {
                            tracing::error!("File dialog error: {e}");
                            Action::App(ViewerMessage::Cancelled)
                        }
                    }
                });
            }
            ViewerMessage::OpenFolderDialog => {
                if self.guard_unsaved(ViewerMessage::OpenFolderDialog) {
                    return Task::none();
                }

                let starting_directory = self
                    .nav
                    .current()
                    .and_then(|image_path| image_path.parent())
                    .and_then(Path::parent)
                    .map(Path::to_path_buf);

                return future(async move {
                    let mut dialog = file_chooser::open::Dialog::new().title("Open Folder");

                    if let Some(directory) = starting_directory {
                        dialog = dialog.directory(directory);
                    }

                    match dialog.open_folder().await {
                        Ok(response) => response.url().to_file_path().map_or_else(
                            |()| Action::App(ViewerMessage::Cancelled),
                            |path| Action::App(ViewerMessage::Open(path)),
                        ),
                        Err(file_chooser::Error::Cancelled) => {
                            Action::App(ViewerMessage::Cancelled)
                        }
                        Err(e) => {
                            tracing::error!("Folder dialog error: {e}");
                            Action::App(ViewerMessage::Cancelled)
                        }
                    }
                });
            }
            ViewerMessage::Open(path) => {
                if is_supported_archive(&path)
                    && self.guard_unsaved(ViewerMessage::Open(path.clone()))
                {
                    return Task::none();
                }
                tasks.push(self.open_path(path));
            }
            ViewerMessage::ArchiveOpened(generation, result) => {
                if generation != self.archive_generation {
                    return Task::none();
                }
                self.archive_opening = false;
                match result {
                    Ok(catalog) => {
                        if catalog.entries().is_empty() {
                            let toast = toaster::Toast::new(format!(
                                "No supported images found in {}",
                                catalog.path().display()
                            ));
                            tasks.push(self.toasts.push(toast).map(Action::App));
                        }
                        let display_queue_index = (!catalog.entries().is_empty()).then_some(0);
                        self.archive = Some(ArchiveView {
                            catalog,
                            generation,
                            index: 0,
                            display_queue_index,
                            last_displayed_at: None,
                            cache: HashMap::new(),
                            pending: HashSet::new(),
                        });
                        self.core.nav_bar_set_toggled(true);
                        tasks.push(self.scroll_archive_into_view());
                        tasks.push(self.load_archive_window());
                    }
                    Err(error) => {
                        self.archive_generation = self.archive_generation.wrapping_add(1);
                        self.archive_files.clear();
                        self.archive_nav_bar_was_active = None;
                        self.hide_sidebars();
                        tracing::error!("Failed to open archive: {error}");
                        tasks.push(
                            self.toasts
                                .push(toaster::Toast::new(format!(
                                    "Failed to open archive: {error}"
                                )))
                                .map(Action::App),
                        );
                    }
                }
            }
            ViewerMessage::ArchiveFilesScanned(generation, result) => {
                if generation != self.archive_generation {
                    return Task::none();
                }

                match result {
                    Ok(files) => {
                        self.archive_files = files;
                        self.archive_cover_unavailable.clear();
                        tasks.push(self.scroll_archive_into_view());
                    }
                    Err(error) => {
                        self.archive_files.clear();
                        tracing::error!("{error}");
                        tasks.push(
                            self.toasts
                                .push(toaster::Toast::new(error))
                                .map(Action::App),
                        );
                    }
                }
            }
            ViewerMessage::ArchiveCoverShow(index) => {
                if self.archive.is_some() {
                    tasks.push(self.load_nearby_archive_covers(index, 1));
                }
            }
            ViewerMessage::ArchiveCoverLoaded(generation, path, result) => {
                if generation != self.archive_generation {
                    return Task::none();
                }
                self.cache.clear_pending_thumbnail(&path);
                match result {
                    Ok(Some(cover)) => self.cache.insert_thumbnail(path, cover.handle),
                    Ok(None) => {
                        self.archive_cover_unavailable.insert(path);
                    }
                    Err(error) => {
                        self.archive_cover_unavailable.insert(path.clone());
                        tracing::warn!(
                            "Failed to load cover thumbnail for {}: {error}",
                            path.display()
                        );
                    }
                }
            }
            ViewerMessage::ArchiveImageLoaded(generation, index, result) => {
                let display_changed = {
                    let Some(archive) = self.archive.as_mut() else {
                        return Task::none();
                    };
                    if generation != archive.generation {
                        return Task::none();
                    }
                    archive.pending.remove(&index);
                    match result {
                        Ok(loaded) => {
                            let center = archive.display_queue_index.unwrap_or(archive.index);
                            let first = center.saturating_sub(3);
                            let last = center
                                .saturating_add(3)
                                .min(archive.catalog.entries().len().saturating_sub(1));
                            if index < first || index > last {
                                return Task::none();
                            }
                            let image = ArchiveCachedImage {
                                handle: loaded.handle.clone(),
                                image: loaded.image,
                                width: loaded.width,
                                height: loaded.height,
                            };
                            let selected = archive.display_queue_index == Some(index);
                            archive.cache.insert(index, image);
                            if selected {
                                archive.index = index;
                                archive.display_queue_index = None;
                                archive.last_displayed_at = Some(Instant::now());
                            }
                            trim_archive_cache(archive);
                            if selected {
                                self.viewport.set_image(
                                    Some(CanvasImage {
                                        handle: loaded.handle,
                                        width: loaded.width,
                                        height: loaded.height,
                                    }),
                                    None,
                                );
                            }
                            selected
                        }
                        Err(error) => {
                            let member = archive.catalog.entries().get(index).map_or_else(
                                || format!("entry {index}"),
                                |entry| entry.name.clone(),
                            );
                            let selected = archive.display_queue_index == Some(index);
                            if selected {
                                archive.display_queue_index = None;
                            }
                            tracing::error!("Failed to load {member} from archive: {error}");
                            if selected {
                                tasks.push(
                                    self.toasts
                                        .push(toaster::Toast::new(format!(
                                            "Failed to load {member}: {error}"
                                        )))
                                        .map(Action::App),
                                );
                            }
                            false
                        }
                    }
                };
                if display_changed {
                    tasks.push(self.load_archive_window());
                }
            }
            ViewerMessage::OpenRecent(_idx) => {}
            ViewerMessage::OpenContaining => {
                self.context_menu_position = None;
                let containing_directory = self
                    .archive
                    .as_ref()
                    .map(|archive| {
                        archive
                            .catalog
                            .path()
                            .parent()
                            .filter(|directory| !directory.as_os_str().is_empty())
                            .unwrap_or_else(|| Path::new("."))
                            .to_path_buf()
                    })
                    .or_else(|| self.nav.dir().map(Path::to_path_buf));
                if let Some(directory) = containing_directory
                    && let Err(error) = open::that_detached(directory)
                {
                    tracing::error!("Failed to open containing folder: {error}");
                }
            }
            ViewerMessage::FolderListScanned(generation, directory, result) => {
                if generation != self.folder_list_generation
                    || self.folder_list_dir.as_ref() != Some(&directory)
                {
                    return Task::none();
                }
                match result {
                    Ok(folders) => self.folder_entries = folders,
                    Err(error) => {
                        tracing::error!("{error}");
                        tasks.push(
                            self.toasts
                                .push(toaster::Toast::new(error))
                                .map(Action::App),
                        );
                    }
                }
            }
            ViewerMessage::FolderSelected(directory) => {
                if self.guard_unsaved(ViewerMessage::FolderSelected(directory.clone())) {
                    return Task::none();
                }
                self.selected_folder = Some(directory.clone());
                self.folder_open_generation = self.folder_open_generation.wrapping_add(1);
                let generation = self.folder_open_generation;
                let include_hidden = self.config.show_hidden_files;
                let sort_mode = self.config.sort_mode;
                let sort_order = self.config.sort_order;
                tasks.push(future(async move {
                    let scan_directory = directory.clone();
                    let result = match tokio::task::spawn_blocking(move || {
                        scan_archive_files(&scan_directory, include_hidden)
                    })
                    .await
                    .map_err(|error| format!("Failed to scan folder: {error}"))
                    .and_then(|result| {
                        result.map_err(|error| format!("Failed to scan folder: {error}"))
                    }) {
                        Ok(archives) => {
                            if let Some((archive, _)) = archives.first() {
                                Ok(Some(archive.clone()))
                            } else {
                                let images =
                                    scan_dir(&directory, include_hidden, sort_mode, sort_order)
                                        .await;
                                Ok(images.into_iter().next())
                            }
                        }
                        Err(error) => Err(error),
                    };
                    Action::App(ViewerMessage::FolderContentScanned(
                        generation, directory, result,
                    ))
                }));
            }
            ViewerMessage::FolderContentScanned(generation, directory, result) => {
                if generation != self.folder_open_generation {
                    return Task::none();
                }
                match result {
                    Ok(path) => tasks.push(self.open_path(path.unwrap_or(directory))),
                    Err(error) => {
                        self.selected_folder = self
                            .archive
                            .as_ref()
                            .and_then(|archive| archive.catalog.path().parent())
                            .or_else(|| self.nav.dir())
                            .map(Path::to_path_buf);
                        tracing::error!("{error}");
                        tasks.push(
                            self.toasts
                                .push(toaster::Toast::new(error))
                                .map(Action::App),
                        );
                    }
                }
            }
            ViewerMessage::FolderListUp(directory) => {
                self.folder_open_generation = self.folder_open_generation.wrapping_add(1);
                self.selected_folder = self.folder_list_dir.clone();
                tasks.push(self.load_folder_list(directory));
            }
            ViewerMessage::MainAreaClicked => {
                if self.core.nav_bar_active()
                    && let Some(position) = self.pointer_position
                {
                    let sidebar_width = if self.is_narrow() {
                        self.window_width
                            .map_or(self.folder_sidebar_width(), |width| {
                                width - f32::from(theme::active().cosmic().spacing.space_xxs)
                            })
                    } else {
                        self.folder_sidebar_width()
                            + if self.is_archive_mode() {
                                self.archive_panel_width()
                            } else {
                                self.image_sidebar_panel_width()
                            }
                    };
                    let above_content = position.y >= 48.0;
                    let has_toolbar = self.viewport.image().is_some() && !self.is_fullscreen;
                    let above_toolbar = !has_toolbar
                        || self
                            .window_height
                            .is_none_or(|height| position.y < height - 72.0);
                    if position.x >= sidebar_width && above_content && above_toolbar {
                        self.nav_auto_visible = false;
                        self.core.nav_bar_set_toggled(false);
                    }
                }
            }
            ViewerMessage::Save => {
                if let (Some(image), Some(path)) = (self.flatten_image(), self.nav.current()) {
                    if let Err(e) = image.save(path) {
                        tracing::error!("Failed to save image: {e}");
                    } else {
                        self.viewport.revert_all();
                        self.cache.remove_full(path);
                        self.viewport.cancel_tool();
                        self.text_editing = false;
                        tasks.push(self.load_full_image(path.clone()));
                    }
                }
            }
            ViewerMessage::SaveAs => {
                let current = self.nav.current();
                let suggested = current
                    .and_then(|path| {
                        path.file_name()
                            .map(|name| name.to_string_lossy().to_string())
                    })
                    .unwrap_or_else(|| "image.png".to_string());
                let directory =
                    current.and_then(|path| path.parent().map(std::path::Path::to_path_buf));

                return future(async move {
                    let mut dialog = file_chooser::save::Dialog::new()
                        .title("Save Image As...".to_string())
                        .file_name(suggested);
                    if let Some(directory) = directory {
                        dialog = dialog.directory(directory);
                    }

                    match dialog.save_file().await {
                        Ok(response) => response
                            .url()
                            .expect("save dialog response carries a valid URL")
                            .to_file_path()
                            .map_or_else(
                                |()| Action::App(ViewerMessage::Cancelled),
                                |path| Action::App(ViewerMessage::SavedAs(path)),
                            ),
                        Err(file_chooser::Error::Cancelled) => {
                            Action::App(ViewerMessage::Cancelled)
                        }
                        Err(e) => {
                            tracing::error!("Save dialog error: {e}");
                            Action::App(ViewerMessage::Cancelled)
                        }
                    }
                });
            }
            ViewerMessage::SavedAs(path) => {
                if let Some(image) = self.flatten_image()
                    && let Err(e) = image.save(&path)
                {
                    tracing::error!("Failed to save image: {e}");
                }

                self.viewport.cancel_tool();
                self.viewport.revert_all();
                return self.resolve_pending();
            }
            ViewerMessage::Quit => {
                return iced::exit();
            }
            ViewerMessage::CloseRequested => {
                if self.has_unsaved_edits() {
                    self.unsaved_dialog = Some(PendingAction::Quit);
                } else {
                    return self.update(ViewerMessage::Quit);
                }
            }
            ViewerMessage::Unsaved(choice) => match choice {
                UnsavedChoice::Save => {
                    let save = self.update(ViewerMessage::Save);
                    return Task::batch([save, self.resolve_pending()]);
                }
                UnsavedChoice::SaveAs => return self.update(ViewerMessage::SaveAs),
                UnsavedChoice::Discard => {
                    self.viewport.cancel_tool();
                    self.viewport.revert_all();
                    self.text_editing = false;
                    return self.resolve_pending();
                }
                UnsavedChoice::Cancel => {
                    self.unsaved_dialog = None;
                }
            },
            ViewerMessage::TextPaste(text) => {
                if self.text_editing && !text.is_empty() {
                    if let Some(preview) = self.viewport.preview_mut()
                        && let Some(t) = preview.as_any_mut().downcast_mut::<TextPreview>()
                    {
                        t.insert_with_attrs(&text);
                    }
                    self.viewport.rebuild_display();
                }
            }
            ViewerMessage::WatcherEvent(evt) => {
                match &evt {
                    WatcherEvent::Modified(path) if path.exists() => {
                        self.cache.remove_full(path);
                        self.cache.remove_thumbnail(path);
                    }
                    WatcherEvent::Modified(path) | WatcherEvent::Removed(path) => {
                        self.cache.clear_pending(path);
                        self.cache.clear_pending_thumbnail(path);
                        self.cache.remove_full(path);
                        self.cache.remove_thumbnail(path);
                        if self.nav.current() == Some(path) {
                            self.nav.deselect();
                        }
                    }
                    WatcherEvent::Created(_) => {}
                    WatcherEvent::Error(err) => {
                        tracing::warn!("watcher error: {err}");
                    }
                }

                if !matches!(evt, WatcherEvent::Error(_)) && !self.watcher_rescan_pending {
                    self.watcher_rescan_pending = true;
                    tasks.push(future(async {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        Action::App(ViewerMessage::WatcherRescan)
                    }));
                }
            }
            ViewerMessage::WatcherRescan => {
                self.watcher_rescan_pending = false;
                tasks.push(self.reload_image_list());
                if let Some(directory) = self.folder_list_dir.clone() {
                    tasks.push(self.load_folder_list(directory));
                }
            }
            ViewerMessage::SetWallpaper => {
                self.context_menu_position = None;
                if let Some(path) = self.nav.current().cloned() {
                    #[cfg(target_os = "linux")]
                    {
                        if is_cosmic_desktop() {
                            match self.config.wallpaper_behavior {
                                viewer_config::WallpaperBehavior::Ask => {
                                    self.available_outputs = get_cosmic_outputs();
                                    if self.available_outputs.len() <= 1 {
                                        return future(async move {
                                            let result = set_wallpaper_cosmic_on(&path, None);
                                            Action::App(ViewerMessage::WallpaperResult(result))
                                        });
                                    }
                                    self.wallpaper_dialog = Some(path);
                                }
                                viewer_config::WallpaperBehavior::AllDisplays => {
                                    return future(async move {
                                        let result = set_wallpaper_cosmic_on(&path, None);
                                        Action::App(ViewerMessage::WallpaperResult(result))
                                    });
                                }
                                viewer_config::WallpaperBehavior::CurrentDisplay => {
                                    let outputs = get_cosmic_outputs();
                                    let output = outputs.first().cloned();
                                    return future(async move {
                                        let result =
                                            set_wallpaper_cosmic_on(&path, output.as_deref());
                                        Action::App(ViewerMessage::WallpaperResult(result))
                                    });
                                }
                            }
                        } else {
                            // Non-COSMIC Linux: set on all outputs
                            return future(async move {
                                let result = set_wallpaper_cosmic_on(&path, None);
                                Action::App(ViewerMessage::WallpaperResult(result))
                            });
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let result = set_wallpaper_portable(&path);
                        return self.update(ViewerMessage::WallpaperResult(result));
                    }
                }
            }
            ViewerMessage::SetWallpaperOn(path, target) => {
                self.wallpaper_dialog = None;
                let output = match target {
                    crate::message::WallpaperTarget::All => None,
                    crate::message::WallpaperTarget::Output(name) => Some(name),
                };
                return future(async move {
                    let result = set_wallpaper_cosmic_on(&path, output.as_deref());
                    Action::App(ViewerMessage::WallpaperResult(result))
                });
            }
            ViewerMessage::CloseWallpaperDialog => {
                self.wallpaper_dialog = None;
            }
            ViewerMessage::WallpaperResult(result) => {
                if let Err(err) = result {
                    tracing::error!("Failed to set wallpaper: {err}");
                }
            }
            ViewerMessage::MoveToTrash => {
                self.context_menu_position = None;
                if let Some(archive) = &self.archive {
                    let path = archive.catalog.path().to_path_buf();
                    let generation = archive.generation;
                    let include_hidden = self.config.show_hidden_files;

                    tasks.push(future(async move {
                        let result = next_archive_in_directory(&path, include_hidden)
                            .map_err(|error| format!("Failed to find the next archive: {error}"))
                            .and_then(|next_path| {
                                trash::delete(&path)
                                    .map_err(|error| {
                                        format!("Failed to move archive to trash: {error}")
                                    })
                                    .map(|()| next_path)
                            });
                        if result.is_ok()
                            && let Err(error) = log_recycled_file(&path, false)
                        {
                            tracing::warn!("Failed to log deleted archive: {error}");
                        }
                        Action::App(ViewerMessage::ArchiveTrashResult(generation, path, result))
                    }));
                } else if let Some(path) = self.nav.current().cloned() {
                    let next_idx = self.nav.index().and_then(|idx| {
                        if idx > 0 {
                            Some(idx - 1)
                        } else if self.nav.total() > 1 {
                            Some(1)
                        } else {
                            None
                        }
                    });
                    if let Some(idx) = next_idx {
                        tasks.push(self.update(ViewerMessage::Nav(NavMessage::GridActivate(idx))));
                    } else {
                        self.viewport.set_image(None, None);
                        self.hide_sidebars();
                    }

                    // Trash the file
                    let file_name = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("file")
                        .to_string();
                    let paths: Arc<[PathBuf]> = Arc::from(vec![path.clone()]);

                    tasks.push(future(async move {
                        let result = trash::delete(&path)
                            .map_err(|e| format!("Failed to move to trash: {e}"));
                        if result.is_ok()
                            && let Err(error) = log_recycled_file(&path, false)
                        {
                            tracing::warn!("Failed to log deleted file: {error}");
                        }
                        Action::App(ViewerMessage::TrashResult(result))
                    }));

                    let label = format!("Moved {file_name} to trash");
                    // Auto-dismiss (the Task `push` returns) needs libcosmic's "tokio" feature.
                    let toast = toaster::Toast::new(label)
                        .action(fl!("toast-undo"), move |id| {
                            ViewerMessage::UndoTrash(id, paths.clone())
                        })
                        .duration(toaster::Duration::Long);
                    tasks.push(self.toasts.push(toast).map(Action::App));
                }
            }
            ViewerMessage::UndoTrash(toast_id, recently_trashed) => {
                self.toasts.remove(toast_id);

                tasks.push(future(async move {
                    let mut items_to_restore = Vec::new();
                    let result = trash::os_limited::list()
                        .map_err(|error| format!("Failed to inspect trash: {error}"))
                        .and_then(|trash_items| {
                            for path in &*recently_trashed {
                                let target_parent = path.parent().unwrap_or_else(|| Path::new("/"));
                                let target_name =
                                    path.file_name().unwrap_or_default().to_string_lossy();

                                for item in &trash_items {
                                    if item.original_parent == target_parent
                                        && item.name == target_name.as_ref()
                                    {
                                        items_to_restore.push(item.clone());
                                        break;
                                    }
                                }
                            }

                            if items_to_restore.is_empty() {
                                Err("Could not find the deleted file in trash".to_string())
                            } else {
                                Ok(items_to_restore)
                            }
                        });
                    Action::App(ViewerMessage::UndoTrashStart(result))
                }));
            }
            ViewerMessage::UndoTrashStart(result) => match result {
                Ok(items) => {
                    tasks.push(future(async move {
                        let restored_paths = items
                            .iter()
                            .map(|item| item.original_parent.join(&item.name))
                            .collect::<Vec<_>>();
                        let result = trash::os_limited::restore_all(items)
                            .map_err(|error| format!("Failed to restore from trash: {error}"));
                        if result.is_ok() {
                            for path in &restored_paths {
                                if let Err(error) = log_recycled_file(path, true) {
                                    tracing::warn!("Failed to log recovered file: {error}");
                                }
                            }
                        }
                        Action::App(ViewerMessage::UndoTrashComplete(result))
                    }));
                }
                Err(error) => {
                    tracing::error!("{error}");
                    tasks.push(
                        self.toasts
                            .push(toaster::Toast::new(error))
                            .map(Action::App),
                    );
                }
            },
            ViewerMessage::UndoTrashComplete(result) => match result {
                Ok(()) => tasks.push(self.reload_image_list()),
                Err(error) => {
                    tracing::error!("{error}");
                    tasks.push(
                        self.toasts
                            .push(toaster::Toast::new(error))
                            .map(Action::App),
                    );
                }
            },
            ViewerMessage::TrashResult(result) => {
                if let Err(e) = result {
                    tracing::error!("failed to move to trash: {e}");
                }
            }
            ViewerMessage::ArchiveTrashResult(generation, trashed_path, result) => {
                if generation != self.archive_generation {
                    return Task::none();
                }

                match result {
                    Ok(next_path) => {
                        let file_name = trashed_path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("file")
                            .to_string();
                        let paths: Arc<[PathBuf]> = Arc::from(vec![trashed_path]);
                        let toast = toaster::Toast::new(format!("Moved {file_name} to trash"))
                            .action(fl!("toast-undo"), move |id| {
                                ViewerMessage::UndoTrash(id, paths.clone())
                            })
                            .duration(toaster::Duration::Long);
                        tasks.push(self.toasts.push(toast).map(Action::App));

                        if let Some(path) = next_path {
                            tasks.push(self.open_path(path));
                        } else {
                            self.archive_generation = self.archive_generation.wrapping_add(1);
                            self.archive = None;
                            self.archive_files.clear();
                            self.archive_opening = false;
                            self.viewport.set_image(None, None);
                            self.archive_nav_bar_was_active = None;
                            self.hide_sidebars();
                            self.context_menu_position = None;

                            if let Some(window_id) = self.core.main_window_id() {
                                tasks.push(self.set_window_title(
                                    format!("No Open File - {}", fl!("app-name")),
                                    window_id,
                                ));
                            }
                        }
                    }
                    Err(error) => {
                        tracing::error!("{error}");
                        tasks.push(
                            self.toasts
                                .push(toaster::Toast::new(error))
                                .map(Action::App),
                        );
                    }
                }
            }
            ViewerMessage::CloseToast(toast_id) => {
                self.toasts.remove(toast_id);
            }
            ViewerMessage::SlideshowTick => {
                if !self.slideshow_active {
                    return Task::none();
                }
                if self
                    .archive
                    .as_ref()
                    .is_some_and(|archive| archive.display_queue_index.is_some())
                    || self
                    .nav
                    .current()
                    .is_some_and(|path| self.cache.is_pending(path))
                {
                    return Task::none();
                }
                let Some(index) = slideshow_next_index(self.selected_index(), self.image_total())
                else {
                    return Task::none();
                };
                return self.update(ViewerMessage::Nav(NavMessage::GridActivate(index)));
            }
            ViewerMessage::KeyPressed(key, modifiers, text) => {
                if matches!(key, Key::Named(Named::Home | Named::End)) {
                    let total = self.image_total();
                    if total > 0 {
                        let idx = if matches!(key, Key::Named(Named::Home)) {
                            0
                        } else {
                            total - 1
                        };
                        if self.is_archive_mode() {
                            return self.update(ViewerMessage::Nav(NavMessage::GridActivate(idx)));
                        }
                        let spacing = f32::from(theme::active().cosmic().spacing.space_s);
                        let thumbnail_size = self.config.thumbnail_size.pixels();
                        return Task::batch(vec![
                            self.update(ViewerMessage::Nav(NavMessage::GridFocus(idx))),
                            self.update(ViewerMessage::Nav(NavMessage::GridScroll(
                                idx as f32 * (thumbnail_size as f32 + spacing),
                            ))),
                            self.update(ViewerMessage::Nav(NavMessage::GridActivate(idx))),
                        ]);
                    }
                }

                if matches!(key, Key::Named(Named::PageUp | Named::PageDown)) {
                    return self
                        .turn_page_from_keyboard(matches!(key, Key::Named(Named::PageDown)));
                }
                if self.context_menu_position.is_some() && matches!(key, Key::Named(Named::Escape))
                {
                    self.context_menu_position = None;
                    return Task::none();
                }

                // Enter applies crop, Escape cancels
                if matches!(key, Key::Named(Named::Enter))
                    && self.viewport.active_tool() == Some(ToolKind::Crop)
                {
                    return self.update(ViewerMessage::Edit(EditMessage::CropApply));
                }

                if matches!(key, Key::Named(Named::Escape))
                    && self.viewport.active_tool() == Some(ToolKind::Crop)
                {
                    return self.update(ViewerMessage::Edit(EditMessage::CropCancel));
                }

                if self.viewport.move_mode && matches!(key, Key::Named(Named::Escape)) {
                    self.viewport.move_mode = false;
                    self.move_target = None;
                    self.viewport.select_target = None;
                    self.move_start = None;
                    return Task::none();
                }

                // Picker open: Escape dismisses just the picker, not markup mode.
                if self.color_picker.get_is_active() && matches!(key, Key::Named(Named::Escape)) {
                    return self.update(ViewerMessage::Edit(EditMessage::ColorPicker(
                        ToggleColorPicker,
                    )));
                }

                if matches!(key, Key::Named(Named::Escape))
                    && self.viewport.active_tool() == Some(ToolKind::Annotate)
                    && !self.text_editing
                {
                    self.viewport.apply_tool();
                    self.viewport.set_active_tool(None);
                    self.viewport.set_preview(None);
                    self.viewport.rebuild_display();
                    return Task::none();
                }

                if matches!(key, Key::Named(Named::Escape)) {
                    if self.core.nav_bar_active() || self.context_page.is_some() {
                        self.hide_sidebars();
                        return Task::none();
                    }
                    return self.update(ViewerMessage::CloseRequested);
                }

                if matches!(key, Key::Named(Named::Delete)) && self.viewport.active_tool().is_none()
                {
                    return self.update(ViewerMessage::MoveToTrash);
                }

                let is_text_editing = self.text_editing
                    && self
                        .viewport
                        .preview_mut()
                        .and_then(|preview| preview.as_any_mut().downcast_mut::<TextPreview>())
                        .is_some();

                let preview = self
                    .viewport
                    .preview_mut()
                    .and_then(|preview| preview.as_any_mut().downcast_mut::<TextPreview>());

                if is_text_editing {
                    let shift = modifiers.shift();

                    if modifiers.control() {
                        if let Key::Character(c) = &key {
                            match c.as_str() {
                                "b" => {
                                    self.text_bold = !self.text_bold;
                                    if let Some(preview) = self.viewport.preview_mut()
                                        && let Some(t) =
                                            preview.as_any_mut().downcast_mut::<TextPreview>()
                                    {
                                        if t.has_selection() {
                                            let bold = self.text_bold;
                                            t.apply_attr_to_selection(|a| {
                                                a.weight(if bold {
                                                    cosmic_text::Weight::BOLD
                                                } else {
                                                    cosmic_text::Weight::NORMAL
                                                })
                                            });
                                        }
                                        t.bold = self.text_bold;
                                    }
                                    self.sync_text_format_models();
                                    return Task::none();
                                }
                                "i" => {
                                    self.text_italic = !self.text_italic;
                                    if let Some(preview) = self.viewport.preview_mut()
                                        && let Some(t) =
                                            preview.as_any_mut().downcast_mut::<TextPreview>()
                                    {
                                        if t.has_selection() {
                                            let italic = self.text_italic;
                                            t.apply_attr_to_selection(|a| {
                                                a.style(if italic {
                                                    cosmic_text::Style::Italic
                                                } else {
                                                    cosmic_text::Style::Normal
                                                })
                                            });
                                        }
                                        t.italic = self.text_italic;
                                    }
                                    self.sync_text_format_models();
                                    return Task::none();
                                }
                                "u" => {
                                    self.text_underline = !self.text_underline;
                                    if let Some(preview) = self.viewport.preview_mut()
                                        && let Some(t) =
                                            preview.as_any_mut().downcast_mut::<TextPreview>()
                                    {
                                        if t.has_selection() {
                                            let underline = self.text_underline;
                                            t.apply_attr_to_selection(|a| {
                                                a.metadata(usize::from(underline))
                                            });
                                        }
                                        t.underline = self.text_underline;
                                    }
                                    self.sync_text_format_models();
                                    return Task::none();
                                }
                                "a" => {
                                    if let Some(preview) = self.viewport.preview_mut()
                                        && let Some(t) =
                                            preview.as_any_mut().downcast_mut::<TextPreview>()
                                    {
                                        t.select_all();
                                    }
                                    return Task::none();
                                }
                                "c" => {
                                    if let Some(preview) = self.viewport.preview_ref()
                                        && let Some(t) =
                                            preview.as_any().downcast_ref::<TextPreview>()
                                        && let Some(sel) = t.copy_selection()
                                    {
                                        return cosmic::iced::clipboard::write(sel);
                                    }
                                    return Task::none();
                                }
                                "v" => {
                                    return cosmic::iced::clipboard::read().map(|opt| {
                                        cosmic::Action::App(ViewerMessage::TextPaste(
                                            opt.unwrap_or_default(),
                                        ))
                                    });
                                }
                                "x" => {
                                    if let Some(preview) = self.viewport.preview_ref()
                                        && let Some(t) =
                                            preview.as_any().downcast_ref::<TextPreview>()
                                        && let Some(sel) = t.copy_selection()
                                    {
                                        let task = cosmic::iced::clipboard::write(sel);
                                        if let Some(preview) = self.viewport.preview_mut()
                                            && let Some(t) =
                                                preview.as_any_mut().downcast_mut::<TextPreview>()
                                        {
                                            t.delete_selection();
                                        }
                                        return task;
                                    }
                                    return Task::none();
                                }
                                _ => {}
                            }
                        }
                        return Task::none();
                    }

                    match &key {
                        Key::Named(Named::Enter) if shift => {
                            if let Some(preview) = preview {
                                preview.editor_action(cosmic_text::Action::Enter);
                            }
                        }
                        Key::Named(Named::Enter | Named::Escape) => {
                            if self.color_picker.get_is_active() {
                                _ = self.color_picker.update::<ViewerMessage>(
                                    color_picker::ColorPickerUpdate::ToggleColorPicker,
                                );
                            }
                            self.viewport.apply_tool();
                            self.text_editing = false;
                            self.text_bold = false;
                            self.text_italic = false;
                            self.text_underline = false;
                            self.viewport.set_active_tool(Some(ToolKind::Annotate));
                            self.viewport.set_preview(Some(Box::new(TextPreview::new(
                                self.annotate_color.0,
                                self.text_font_size,
                                self.text_font_family,
                                false,
                                false,
                                false,
                                self.text_alignment,
                                fl!("type-here"),
                            ))));
                            self.sync_text_format_models();
                        }
                        Key::Named(Named::Backspace) => {
                            if let Some(preview) = preview {
                                preview.editor_action(cosmic_text::Action::Backspace);
                            }
                        }
                        Key::Named(Named::Delete) => {
                            if let Some(preview) = preview {
                                preview.editor_action(cosmic_text::Action::Delete);
                            }
                        }
                        Key::Named(Named::ArrowLeft) => {
                            if let Some(preview) = preview {
                                preview.motion_with_shift(cosmic_text::Motion::Left, shift);
                            }
                        }
                        Key::Named(Named::ArrowRight) => {
                            if let Some(preview) = preview {
                                preview.motion_with_shift(cosmic_text::Motion::Right, shift);
                            }
                        }
                        Key::Named(Named::ArrowUp) => {
                            if let Some(preview) = preview {
                                preview.motion_with_shift(cosmic_text::Motion::Up, shift);
                            }
                        }
                        Key::Named(Named::ArrowDown) => {
                            if let Some(preview) = preview {
                                preview.motion_with_shift(cosmic_text::Motion::Down, shift);
                            }
                        }
                        Key::Named(Named::Home) => {
                            if let Some(preview) = preview {
                                preview.motion_with_shift(cosmic_text::Motion::Home, shift);
                            }
                        }
                        Key::Named(Named::End) => {
                            if let Some(preview) = preview {
                                preview.motion_with_shift(cosmic_text::Motion::End, shift);
                            }
                        }
                        Key::Character(c) if c.as_str() == " " => {
                            if let Some(preview) = preview {
                                preview.insert_with_attrs(" ");
                            }
                        }
                        _ => {
                            if let Some(txt) = &text
                                && let Some(preview) = preview
                            {
                                for ch in txt.chars() {
                                    let mut buf = [0u8; 4];
                                    preview.insert_with_attrs(ch.encode_utf8(&mut buf));
                                }
                            }
                        }
                    }

                    let is_modifier = matches!(
                        key,
                        Key::Named(
                            Named::Shift
                                | Named::Control
                                | Named::Alt
                                | Named::Super
                                | Named::CapsLock
                        )
                    );
                    if !is_modifier
                        && let Some(preview) = self.viewport.preview_mut()
                        && let Some(t) = preview.as_any_mut().downcast_mut::<TextPreview>()
                    {
                        if !t.sync_format_over_selection() {
                            t.sync_format_at_cursor();
                        }
                        self.text_bold = t.bold;
                        self.text_italic = t.italic;
                        self.text_underline = t.underline;
                        self.text_alignment = t.alignment;
                        self.text_font_size = t.font_size;
                        self.text_font_family = t.font_family;
                        self.text_font_index =
                            self.font_families.iter().position(|&f| f == t.font_family);
                        self.annotate_color = AnnotateColor(t.color);
                    }
                    self.sync_text_format_models();
                } else if modifiers == Modifiers::NONE
                    && let Key::Character(character) = &key
                    && character.as_str() == " "
                {
                    self.nav_auto_visible = false;
                    self.core.nav_bar_set_toggled(!self.core.nav_bar_active());
                    return Task::none();
                } else if modifiers == Modifiers::NONE
                    && let Key::Character(character) = &key
                    && character.as_str().eq_ignore_ascii_case("o")
                {
                    return self.update(ViewerMessage::OpenFileDialog);
                } else if modifiers == Modifiers::NONE
                    && let Key::Character(character) = &key
                    && character.as_str().eq_ignore_ascii_case("a")
                {
                    self.slideshow_active = !self.slideshow_active;
                    return self
                        .toasts
                        .push(toaster::Toast::new(if self.slideshow_active {
                            "Slideshow mode on"
                        } else {
                            "Slideshow mode off"
                        }))
                        .map(Action::App);
                } else if !modifiers.control()
                    && !modifiers.alt()
                    && !modifiers.logo()
                    && let Key::Character(character) = &key
                    && (character.as_str().eq_ignore_ascii_case("q")
                        || character.as_str().eq_ignore_ascii_case("w"))
                {
                    self.page_turn_delay_ms = adjust_page_turn_delay(
                        self.page_turn_delay_ms,
                        character.as_str().eq_ignore_ascii_case("q"),
                    );
                    return self
                        .toasts
                        .push(toaster::Toast::new(format!(
                            "Page-turn delay: {} ms",
                            self.page_turn_delay_ms
                        )))
                        .map(Action::App);
                } else if modifiers == Modifiers::NONE
                    && let Key::Character(character) = &key
                    && let Some(digit) = character.as_str().parse::<usize>().ok()
                    && let Some(idx) = viewing_position_index(self.image_total(), digit)
                {
                    if self.is_archive_mode() {
                        return self.update(ViewerMessage::Nav(NavMessage::GridActivate(idx)));
                    }
                    let spacing = f32::from(theme::active().cosmic().spacing.space_s);
                    let thumbnail_size = self.config.thumbnail_size.pixels();
                    return Task::batch(vec![
                        self.update(ViewerMessage::Nav(NavMessage::GridFocus(idx))),
                        self.update(ViewerMessage::Nav(NavMessage::GridScroll(
                            idx as f32 * (thumbnail_size as f32 + spacing),
                        ))),
                        self.update(ViewerMessage::Nav(NavMessage::GridActivate(idx))),
                    ]);
                } else if modifiers == Modifiers::NONE
                    && (matches!(key, Key::Named(Named::ArrowLeft))
                        || matches!(key, Key::Named(Named::ArrowUp)))
                {
                    return self.turn_page_from_keyboard(false);
                } else if modifiers == Modifiers::NONE
                    && (matches!(key, Key::Named(Named::ArrowRight))
                        || matches!(key, Key::Named(Named::ArrowDown)))
                {
                    return self.turn_page_from_keyboard(true);
                } else if let Some(msg) = keyboard_shortcut_handler(key, modifiers, text) {
                    return self.update(msg);
                }
            }
            ViewerMessage::WindowResized(size) => {
                self.window_width = Some(size.width);
                self.window_height = Some(size.height);
                if let Some(position) = self.pointer_position {
                    self.update_sidebar_hover(position);
                }
                let narrow = self.is_narrow();
                if !self.is_fullscreen && narrow != self.was_narrow {
                    if narrow && self.core().nav_bar_active() {
                        self.core.nav_bar_toggle_condensed();
                    }
                    self.was_narrow = narrow;
                }
            }
            ViewerMessage::Nav(msg) => match msg {
                NavMessage::ScanComplete(dir, images, select, generation) => {
                    if generation != self.archive_generation {
                        return Task::none();
                    }
                    self.archive = None;
                    self.archive_opening = false;
                    self.viewport.cancel_tool();
                    self.viewport.set_image(None, None);
                    self.hide_sidebars();

                    self.nav.set_images(dir, images, select.as_deref());

                    if self.nav.index().is_none() && !self.nav.is_empty() {
                        self.nav.select(0);
                    }

                    self.rebuild_nav_handles();
                    if !self.nav.is_empty() {
                        let idx = self.nav.index().unwrap_or(0);
                        tasks.push(self.load_nearby_thumbnails(idx, 10));
                    }

                    // Load the selected image at full resolution.
                    if let Some(idx) = self.nav.index() {
                        if let Some(path) = self.nav.current().cloned() {
                            tasks.push(self.load_full_image(path));
                        }

                        let offset = self.grid_scroll_offset(idx);
                        tasks.push(scroll_to(
                            self.scroll_id.clone(),
                            AbsoluteOffset {
                                x: Some(0.0),
                                y: Some(offset),
                            },
                        ));
                    }
                }
                NavMessage::NavThumbnailShow(img) => {
                    if self.is_archive_mode() {
                        return Task::none();
                    }
                    if self
                        .nav_handles
                        .get(img)
                        .is_some_and(std::option::Option::is_none)
                        && let Some(path) = self.nav.images().get(img).cloned()
                    {
                        if let Some(handle) = self.cache.get_thumbnail(&path) {
                            if let Some(slot) = self.nav_handles.get_mut(img) {
                                *slot = Some(handle);
                            }
                        } else if !self.cache.is_thumbnail_pending(&path) {
                            self.cache.set_thumbnail_pending(path.clone());
                            let max_size = self.config.thumbnail_size.pixels();
                            let cache = self.cache.clone();

                            tasks.push(future(async move {
                                match load_thumbnail(path.clone(), max_size).await {
                                    Ok(loaded) => {
                                        cache.insert_thumbnail(loaded.path.clone(), loaded.handle);
                                        Action::App(ViewerMessage::Image(
                                            ImageMessage::ThumbnailReady(
                                                loaded.path,
                                                loaded.width,
                                                loaded.height,
                                            ),
                                        ))
                                    }
                                    Err(_) => Action::App(ViewerMessage::Image(
                                        ImageMessage::LoadError(path),
                                    )),
                                }
                            }));
                        }
                    }
                }
                NavMessage::NavThumbnailHide(img) => {
                    if self.is_archive_mode() {
                        return Task::none();
                    }
                    if let Some(slot) = self.nav_handles.get_mut(img) {
                        *slot = None;
                    }

                    if Some(img) != self.nav.index()
                        && let Some(path) = self.nav.images().get(img)
                    {
                        self.cache.remove_full(path);
                    }
                }
                NavMessage::GridActivate(idx) => {
                    if self.archive.is_some() {
                        if archive_read_queue_is_full() {
                            return Task::none();
                        }
                        tasks.push(self.select_archive_image(idx));
                    } else {
                        if self.nav.index() != Some(idx)
                            && self.guard_unsaved(ViewerMessage::Nav(NavMessage::GridActivate(idx)))
                        {
                            return Task::none();
                        }
                        if !self.text_editing
                            && let Some(path) = self.nav.select(idx)
                        {
                            let path = path.clone();

                            self.viewport.cancel_tool();
                            self.text_editing = false;
                            if self.color_picker.get_is_active() {
                                _ = self
                                    .color_picker
                                    .update::<ViewerMessage>(ColorPickerUpdate::ToggleColorPicker);
                            }

                            if let Some(cached) = self.cache.get_full(&path) {
                                self.viewport.revert_all();
                                self.viewport.set_image(
                                    Some(CanvasImage {
                                        handle: cached.handle,
                                        width: cached.width,
                                        height: cached.height,
                                    }),
                                    Some(cached.image),
                                );
                            }
                            // Don't clear the viewport - keep the previous image
                            // visible until the new one loads

                            tasks.push(self.load_full_image(path));
                            let images = self.nav.images().to_vec();
                            for (adj_idx, adj_path) in images.iter().enumerate() {
                                // distance from the just-activated image to this neighbor;
                                // skip the activated image itself, which is loaded above.
                                let dist = idx.abs_diff(adj_idx);
                                if dist != 0
                                    && dist <= 1
                                    && self.cache.get_full(adj_path).is_none()
                                    && !self.cache.is_pending(adj_path)
                                {
                                    tasks.push(self.load_full_image(adj_path.clone()));
                                } else if dist > 2 {
                                    self.cache.remove_full(adj_path);
                                }
                            }
                        }
                        if self.nav.index() == Some(idx) {
                            tasks.push(self.scroll_image_into_view(idx));
                        }
                    }
                }
                NavMessage::GridFocus(idx) => {
                    if self.is_archive_mode() {
                        return Task::none();
                    }
                    if let Some(p) = self.nav.select(idx) {
                        return focus(Id::new(format!("img-{}-{idx}", p.to_string_lossy())));
                    }
                }
                NavMessage::GridScroll(offset) => {
                    if self.is_archive_mode() {
                        return Task::none();
                    }
                    let thumbnail_size = self.config.thumbnail_size.pixels();

                    if let Some(cur_viewport) = self.cur_scroll.as_ref() {
                        let mut bounds = cur_viewport.bounds();
                        bounds.x = 0.;
                        let abs_offset = cur_viewport.absolute_offset();
                        bounds.y = abs_offset.y;

                        if !bounds.contains(Point::new(1., offset))
                            || !bounds.contains(Point::new(1., offset + thumbnail_size as f32))
                        {
                            tasks.push(scroll_to(
                                self.scroll_id.clone(),
                                AbsoluteOffset {
                                    x: Some(0.0),
                                    y: Some(offset),
                                },
                            ));
                        }
                    }
                }
                NavMessage::DirectoryRefreshed(images) => {
                    if self.is_archive_mode() {
                        return Task::none();
                    }
                    let selected = self.nav.current().cloned();
                    let dir = self.nav.dir().map(std::path::Path::to_path_buf);
                    if let Some(dir) = dir {
                        self.nav.set_images(dir, images, selected.as_deref());
                        self.rebuild_nav_handles();

                        if !self.nav.is_empty() {
                            let idx = self.nav.index().unwrap_or(0);
                            tasks.push(self.load_nearby_thumbnails(idx, 10));
                            tasks.push(self.scroll_image_into_view(idx));
                        }

                        if let Some(path) = self.nav.current().cloned()
                            && self.cache.get_full(&path).is_none()
                        {
                            tasks.push(self.load_full_image(path));
                        }
                    }
                }
            },
            ViewerMessage::Image(msg) => match msg {
                ImageMessage::ThumbnailReady(path, _, _) => {
                    if let Some(handle) = self.cache.get_thumbnail(&path)
                        && let Some(idx) = self.nav.images().iter().position(|pos| pos == &path)
                        && let Some(slot) = self.nav_handles.get_mut(idx)
                    {
                        *slot = Some(handle);
                    }
                }
                ImageMessage::ImageReady(path) => {
                    if let Some(idx) = self.nav.index() {
                        if self.nav.current() == Some(&path) {
                            // Clear any tool that is active when reselecting a new image.
                            if self.viewport.active_tool().is_some() {
                                self.viewport.cancel_tool();
                            }

                            // Set the selected image to canvas image.
                            if let Some(cached) = self.cache.get_full(&path) {
                                self.viewport.set_image(
                                    Some(CanvasImage {
                                        handle: cached.handle,
                                        width: cached.width,
                                        height: cached.height,
                                    }),
                                    Some(cached.image),
                                );
                                if self.config.show_navbar || self.nav_auto_visible {
                                    self.core.nav_bar_set_toggled(true);
                                }
                            }
                        }
                        tasks.push(self.load_nearby_thumbnails(idx, 5));
                    }
                }
                ImageMessage::LoadError(path) => {
                    self.cache.clear_pending(&path);
                    self.cache.clear_pending_thumbnail(&path);
                }
            },
            ViewerMessage::Context(page) => {
                self.context_menu_position = None;
                if !self.has_sidebar_content() {
                    self.hide_sidebars();
                    return Task::none();
                }
                if self.context_page == Some(page) {
                    self.context_page = None;
                } else {
                    self.context_page = Some(page);
                }

                self.set_show_context(self.context_page.is_some());
            }
            ViewerMessage::Canvas(msg) => match msg {
                CanvasMessage::ContextMenu(point) => {
                    self.context_menu_position = point;
                }
                CanvasMessage::PreviousPage => return self.turn_page_from_wheel(false),
                CanvasMessage::NextPage => return self.turn_page_from_wheel(true),
                CanvasMessage::ZoomIn => self.zoom_by(1.25),
                CanvasMessage::ZoomOut => self.zoom_by(1.0 / 1.25),
                CanvasMessage::ZoomBy(factor) => self.zoom_by(factor),
                CanvasMessage::Pan(pan) => {
                    let bounds = self.viewport.last_bounds().get();
                    if self.viewport.active_tool() == Some(ToolKind::Crop) {
                        let zoom = self.viewport.zoom();
                        let size = self.viewport.image_size();
                        let crop = self
                            .viewport
                            .preview_mut()
                            .and_then(|p| p.as_any_mut().downcast_mut::<CropSelection>());

                        if let Some(size) = size {
                            let fit_scale =
                                (bounds.width / size.width).min(bounds.height / size.height);
                            // Pan limit = how far the zoomed image extends past the static crop frame.
                            let (rw, rh) =
                                crop.as_ref().map_or((size.width, size.height), |crop| {
                                    (crop.region().width, crop.region().height)
                                });
                            let max_x = fit_scale * size.width.mul_add(zoom, -rw).max(0.0) / 2.0;
                            let max_y = fit_scale * size.height.mul_add(zoom, -rh).max(0.0) / 2.0;

                            let dx = pan.x.clamp(-max_x, max_x);
                            let dy = pan.y.clamp(-max_y, max_y);
                            let dv = Vector::new(dx, dy);
                            if let Some(crop) = crop {
                                // TODO do we need to update with the zoom already applied?
                                crop.pan(dv / fit_scale);
                            }

                            self.viewport.set_pan(dv);
                        }
                    } else if let Some(size) = self.viewport.image_size() {
                        let fit_scale =
                            (bounds.width / size.width).min(bounds.height / size.height);
                        let scale = self.viewport.zoom() * fit_scale;
                        // Clamp so the zoomed image can't be dragged past the view edges.
                        let max_x = size.width.mul_add(scale, -bounds.width).max(0.0) / 2.0;
                        let max_y = size.height.mul_add(scale, -bounds.height).max(0.0) / 2.0;
                        self.viewport.set_pan(Vector::new(
                            pan.x.clamp(-max_x, max_x),
                            pan.y.clamp(-max_y, max_y),
                        ));
                    } else {
                        self.viewport.set_pan(pan);
                    }
                }
                CanvasMessage::FitToView => {
                    if self.viewport.active_tool() != Some(ToolKind::Crop) {
                        self.viewport.set_zoom(1.0);
                        self.viewport.set_pan(Vector::ZERO);
                    }
                }
                CanvasMessage::ActualSize => {
                    let bounds = self.viewport.last_bounds().get();
                    let viewport_size = Size::new(bounds.width, bounds.height);
                    self.viewport.zoom_to_actual_size(viewport_size);
                }
                CanvasMessage::Fullscreen => {
                    self.is_fullscreen = !self.is_fullscreen;

                    if self.is_fullscreen {
                        self.saved_nav_toggled = self.core.nav_bar_active();
                        self.core.window.show_headerbar = false;
                        self.core.nav_bar_set_toggled(false);
                    } else {
                        self.core.window.show_headerbar = true;
                        self.core.nav_bar_set_toggled(self.saved_nav_toggled);
                    }

                    if let Some(window_id) = self.core.main_window_id() {
                        return window::set_mode(
                            window_id,
                            if self.is_fullscreen {
                                window::Mode::Fullscreen
                            } else {
                                window::Mode::Windowed
                            },
                        );
                    }
                }
                CanvasMessage::ToolStart(point) => {
                    if self.context_menu_position.is_some() {
                        self.context_menu_position = None;
                        return Task::none();
                    }

                    let s_target = self.viewport.select_target;
                    if self.viewport.move_mode {
                        let hit = self.viewport.operations_mut().iter().enumerate().rposition(
                            |(i, op)| {
                                op.movable() && op.hit_test(point, s_target.is_some_and(|s| s == i))
                            },
                        );

                        self.move_target = hit;
                        self.viewport.select_target = hit;
                        self.move_start = Some(point);
                        self.viewport.tool_dragging = true;
                        return Task::none();
                    }

                    if self.viewport.active_tool() == Some(ToolKind::Annotate)
                        && matches!(self.annotate_tool, AnnotateTool::Text)
                    {
                        if self.text_editing {
                            let on_box = self
                                .viewport
                                .preview_ref()
                                .and_then(|p| p.as_any().downcast_ref::<TextPreview>())
                                .is_some_and(|t| t.handle_at(point) != TextDragHandle::None);

                            if on_box {
                                if let Some(size) = self.viewport.image_size()
                                    && let Some(preview) = self.viewport.preview_mut()
                                {
                                    preview.on_press(point, size);
                                    self.viewport.tool_dragging = true;
                                }
                                if let Some(preview) = self.viewport.preview_mut()
                                    && let Some(t) =
                                        preview.as_any_mut().downcast_mut::<TextPreview>()
                                {
                                    if !t.sync_format_over_selection() {
                                        t.sync_format_at_cursor();
                                    }
                                    self.text_bold = t.bold;
                                    self.text_italic = t.italic;
                                    self.text_underline = t.underline;
                                    self.text_alignment = t.alignment;
                                    self.text_font_size = t.font_size;
                                    self.text_font_family = t.font_family;
                                    self.text_font_index = self
                                        .font_families
                                        .iter()
                                        .position(|&font| font == t.font_family);
                                    self.annotate_color = AnnotateColor(t.color);
                                }
                                self.sync_text_format_models();
                                return Task::none();
                            }

                            if self.color_picker.get_is_active() {
                                _ = self.color_picker.update::<ViewerMessage>(
                                    cosmic::widget::color_picker::ColorPickerUpdate::ToggleColorPicker,
                                );
                            }
                            self.viewport.apply_tool();
                            self.text_editing = false;
                            self.viewport.set_active_tool(Some(ToolKind::Annotate));
                            self.viewport.set_preview(Some(Box::new(TextPreview::new(
                                self.annotate_color.0,
                                self.text_font_size,
                                self.text_font_family,
                                self.text_bold,
                                self.text_italic,
                                self.text_underline,
                                self.text_alignment,
                                fl!("type-here"),
                            ))));
                            self.viewport.rebuild_display();
                            return Task::none();
                        }

                        let re_edit = {
                            let ops = self.viewport.operations_mut();
                            let hit = ops.iter().rposition(|op| {
                                op.as_any()
                                    .downcast_ref::<TextOperation>()
                                    .is_some_and(|t| t.hit_test(point))
                            });

                            hit.and_then(|idx| {
                                let op = ops.remove(idx);
                                op.as_any()
                                    .downcast_ref::<TextOperation>()
                                    .map(viewer_tools::annotate::TextOperation::to_preview)
                            })
                        };

                        if let Some(preview) = re_edit {
                            self.text_bold = preview.bold;
                            self.text_italic = preview.italic;
                            self.text_underline = preview.underline;
                            self.text_font_size = preview.font_size;
                            self.text_font_family = preview.font_family;
                            self.text_alignment = preview.alignment;
                            self.annotate_color = AnnotateColor(preview.color);
                            self.text_editing = true;
                            self.viewport.set_preview(Some(Box::new(preview)));
                            self.viewport.rebuild_display();
                            self.sync_text_format_models();
                            return Task::none();
                        }

                        self.viewport.set_preview(Some(Box::new(TextPreview::new(
                            self.annotate_color.0,
                            self.text_font_size,
                            self.text_font_family,
                            self.text_bold,
                            self.text_italic,
                            self.text_underline,
                            self.text_alignment,
                            fl!("type-here"),
                        ))));
                    }

                    if let Some(size) = self.viewport.image_size()
                        && let Some(preview) = self.viewport.preview_mut()
                    {
                        preview.on_press(point, size);
                        self.viewport.tool_dragging = true;
                    }
                }
                CanvasMessage::ToolDrag(point) => {
                    if self.viewport.move_mode {
                        if let Some(idx) = self.move_target
                            && let Some(start) = self.move_start
                        {
                            let dx = point.x - start.x;
                            let dy = point.y - start.y;
                            if let Some(op) = self.viewport.operations_mut().get_mut(idx) {
                                op.translate(dx, dy);
                            }
                            self.move_start = Some(point);
                        }
                    } else if let Some(size) = self.viewport.image_size()
                        && let Some(preview) = self.viewport.preview_mut()
                    {
                        preview.on_drag(point, size);
                    }

                    if let Some(preview) = self.viewport.preview_mut()
                        && let Some(t) = preview.as_any_mut().downcast_mut::<TextPreview>()
                    {
                        if !t.sync_format_over_selection() {
                            t.sync_format_at_cursor();
                        }
                        self.text_bold = t.bold;
                        self.text_italic = t.italic;
                        self.text_underline = t.underline;
                        self.text_alignment = t.alignment;
                    } else {
                        self.sync_text_format_models();
                    }
                }
                CanvasMessage::ToolEnd => {
                    if self.viewport.move_mode {
                        // TODO if have move target and toolbar selects color, size?, or text formatting, update the move target...
                        self.move_target = None;
                        self.move_start = None;
                        self.viewport.tool_dragging = false;
                        return Task::none();
                    }
                    self.viewport.tool_dragging = false;
                    if let Some(size) = self.viewport.image_size()
                        && let Some(preview) = self.viewport.preview_mut()
                    {
                        preview.on_release(Point::ORIGIN, size);
                    }

                    if let Some(preview) = self.viewport.preview_mut()
                        && let Some(t) = preview.as_any_mut().downcast_mut::<TextPreview>()
                    {
                        if !t.sync_format_over_selection() {
                            t.sync_format_at_cursor();
                        }
                        self.text_bold = t.bold;
                        self.text_italic = t.italic;
                        self.text_underline = t.underline;
                        self.text_alignment = t.alignment;
                    } else {
                        self.sync_text_format_models();
                    }

                    // Crop is applied only via Apply/Enter, never on drag-release, so the frame
                    // stays live for further adjust/pan and behaves the same in Custom and ratio modes.

                    // Set text_editing flag when text preview enters editing mode
                    if self.viewport.active_tool() == Some(ToolKind::Annotate)
                        && matches!(self.annotate_tool, AnnotateTool::Text)
                        && let Some(preview) = self.viewport.preview_mut()
                        && let Some(text_preview) =
                            preview.as_any_mut().downcast_mut::<TextPreview>()
                    {
                        self.text_editing = text_preview.is_editing();
                    }

                    // Auto-commit for annotation, each stroke goes on the undo stack
                    if self.viewport.active_tool() == Some(ToolKind::Annotate)
                        && !matches!(self.annotate_tool, AnnotateTool::Text)
                    {
                        self.viewport.apply_tool();
                        self.viewport.set_active_tool(Some(ToolKind::Annotate));
                        let preview: Box<dyn ToolOperation> = match self.annotate_tool {
                            AnnotateTool::Highlighter => Box::new(HighlighterPreview::new(
                                self.annotate_color.0,
                                self.annotate_stroke_size,
                            )),
                            AnnotateTool::Rectangle
                            | AnnotateTool::Ellipse
                            | AnnotateTool::Block
                            | AnnotateTool::Line
                            | AnnotateTool::Arrow
                            | AnnotateTool::Star
                            | AnnotateTool::Polygon => {
                                let kind = match self.annotate_tool {
                                    AnnotateTool::Rectangle => ShapeKind::Rectangle,
                                    AnnotateTool::Ellipse => ShapeKind::Ellipse,
                                    AnnotateTool::Block => ShapeKind::Block,
                                    AnnotateTool::Line => ShapeKind::Line,
                                    AnnotateTool::Arrow => ShapeKind::Arrow,
                                    AnnotateTool::Star => ShapeKind::Star,
                                    AnnotateTool::Polygon => ShapeKind::Polygon,
                                    _ => unreachable!(),
                                };
                                Box::new(ShapePreview::new(
                                    kind,
                                    self.annotate_color.0,
                                    self.annotate_stroke_size,
                                ))
                            }
                            _ => Box::new(PenPreview::new(
                                self.annotate_color.0,
                                self.annotate_stroke_size,
                            )),
                        };
                        self.viewport.set_preview(Some(preview));
                    }
                }
            },
            ViewerMessage::Edit(msg) => {
                self.context_menu_position = None;
                if !matches!(msg, EditMessage::ColorPicker(_)) && self.color_picker.get_is_active()
                {
                    if let Some(color) = self.color_picker.get_applied_color() {
                        self.annotate_color = AnnotateColor(color);
                        if let Some(select_target) = self.viewport.select_target {
                            self.viewport.operations_mut()[select_target].set_color(color);
                        }

                        self.save_last_color();
                    }
                    _ = self.color_picker.update::<ViewerMessage>(
                        cosmic::widget::color_picker::ColorPickerUpdate::ToggleColorPicker,
                    );
                }
                match msg {
                    EditMessage::Annotate => {
                        if self.viewport.active_tool() != Some(ToolKind::Annotate) {
                            self.viewport.set_active_tool(Some(ToolKind::Annotate));
                            return self.update(ViewerMessage::Edit(EditMessage::AnnotateTool(
                                self.annotate_tool,
                            )));
                        }
                    }
                    EditMessage::AnnotateApply => {
                        self.viewport.apply_tool();
                        self.viewport.set_active_tool(None);
                        self.viewport.set_preview(None);
                        self.text_editing = false;
                        self.show_text_format_menu = false;
                        self.viewport.tool_dragging = false;
                        self.viewport.move_mode = false;
                    }
                    EditMessage::AnnotateCancel => {
                        if self.text_editing {
                            if self.color_picker.get_is_active() {
                                _ = self
                                    .color_picker
                                    .update::<ViewerMessage>(ColorPickerUpdate::ToggleColorPicker);
                            }
                            self.text_editing = false;
                        }
                        self.viewport.cancel_tool();
                        self.viewport.revert_all();
                        self.viewport.set_active_tool(None);
                        self.viewport.set_preview(None);
                        self.viewport.move_mode = false;
                        // Restore working image from cache so rotation etc. still works
                        if let Some(path) = self.nav.current().cloned()
                            && let Some(cached) = self.cache.get_full(&path)
                        {
                            self.viewport.set_image(
                                Some(CanvasImage {
                                    handle: cached.handle,
                                    width: cached.width,
                                    height: cached.height,
                                }),
                                Some(cached.image),
                            );
                        }
                    }
                    EditMessage::AnnotateStroke(size) => {
                        if self.annotate_tool == AnnotateTool::Highlighter {
                            let sizes: [f32; 7] = [8., 10., 12., 14., 16., 18., 20.];

                            if let Some((&size, select_target)) =
                                sizes.get(size).zip(self.viewport.select_target)
                            {
                                self.viewport.operations_mut()[select_target]
                                    .set_annotation_stroke(size);

                                self.annotate_stroke_size = size;
                                if let Some(highlighter) =
                                    self.viewport.preview_mut().and_then(|preview| {
                                        preview.as_any_mut().downcast_mut::<HighlighterPreview>()
                                    })
                                {
                                    highlighter.width = size;
                                }
                            }
                        } else {
                            let sizes: [f32; 9] = [2., 4., 6., 8., 10., 12., 16., 24., 32.];
                            if let Some(&size) = sizes.get(size) {
                                if let Some(o) = self
                                    .viewport
                                    .select_target
                                    .and_then(|i| self.viewport.operations_mut().get_mut(i))
                                {
                                    o.set_annotation_stroke(size);
                                }

                                self.annotate_stroke_size = size;
                                if let Some(preview) = self.viewport.preview_mut() {
                                    if let Some(pen) =
                                        preview.as_any_mut().downcast_mut::<PenPreview>()
                                    {
                                        pen.width = size;
                                    } else if let Some(shape) =
                                        preview.as_any_mut().downcast_mut::<ShapePreview>()
                                    {
                                        shape.width = size;
                                    }
                                }
                            }
                        }
                    }
                    EditMessage::AnnotateTool(tool) => {
                        if matches!(self.annotate_tool, AnnotateTool::Text)
                            && !matches!(tool, AnnotateTool::Text)
                        {
                            if self
                                .viewport
                                .preview_mut()
                                .is_some_and(|p| p.as_any().downcast_ref::<TextPreview>().is_some())
                            {
                                self.viewport.apply_tool_continue_edit();
                            }
                            self.text_editing = false;
                        }
                        self.viewport.select_target = None;
                        self.annotate_tool = tool;
                        self.show_text_format_menu = false;
                        self.viewport.move_mode = false;

                        match tool {
                            AnnotateTool::Highlighter => {
                                self.viewport
                                    .set_preview(Some(Box::new(HighlighterPreview::new(
                                        self.annotate_color.0,
                                        self.annotate_stroke_size,
                                    ))));
                            }
                            AnnotateTool::Pen => {
                                self.viewport.set_preview(Some(Box::new(PenPreview::new(
                                    self.annotate_color.0,
                                    self.annotate_stroke_size,
                                ))));
                            }
                            AnnotateTool::Rectangle
                            | AnnotateTool::Ellipse
                            | AnnotateTool::Line
                            | AnnotateTool::Arrow
                            | AnnotateTool::Star
                            | AnnotateTool::Block
                            | AnnotateTool::Polygon => {
                                if self.shape_popup {
                                    self.shape_popup = false;
                                }
                                let kind = match tool {
                                    AnnotateTool::Rectangle => ShapeKind::Rectangle,
                                    AnnotateTool::Block => ShapeKind::Block,
                                    AnnotateTool::Ellipse => ShapeKind::Ellipse,
                                    AnnotateTool::Line => ShapeKind::Line,
                                    AnnotateTool::Arrow => ShapeKind::Arrow,
                                    AnnotateTool::Star => ShapeKind::Star,
                                    AnnotateTool::Polygon => ShapeKind::Polygon,
                                    _ => unreachable!(),
                                };
                                self.selected_shape = tool;
                                self.viewport.set_preview(Some(Box::new(ShapePreview::new(
                                    kind,
                                    self.annotate_color.0,
                                    self.annotate_stroke_size,
                                ))));
                            }
                            AnnotateTool::Text => {
                                self.viewport.set_preview(Some(Box::new(TextPreview::new(
                                    self.annotate_color.0,
                                    self.text_font_size,
                                    self.text_font_family,
                                    self.text_bold,
                                    self.text_italic,
                                    self.text_underline,
                                    self.text_alignment,
                                    fl!("type-here"),
                                ))));
                                self.viewport.set_active_tool(Some(ToolKind::Annotate));
                            }
                        }
                    }
                    EditMessage::AnnotateColor(color) => {
                        self.annotate_color = color;
                        self.save_last_color();
                        // TODO use active selection
                        if let Some(o) = self
                            .viewport
                            .select_target
                            .and_then(|i| self.viewport.operations_mut().get_mut(i))
                        {
                            if let Some(text) = o.as_any_mut().downcast_mut::<TextOperation>() {
                                if let Some(op) = text.as_any_mut().downcast_mut::<TextOperation>()
                                {
                                    let mut p = op.to_preview();
                                    let c = color.0;

                                    p.select_all();
                                    p.apply_attr_to_selection(|a| a.color(text_color_rgba(c)));

                                    if let Some(committed) = p.commit() {
                                        *o = committed;
                                    }
                                }
                            } else {
                                o.set_color(color.0);
                            }
                        }

                        // Update the active preview's color if one exists
                        if let Some(preview) = self.viewport.preview_mut() {
                            if let Some(pen) = preview.as_any_mut().downcast_mut::<PenPreview>() {
                                pen.color = color.0;
                            } else if let Some(highlighter) =
                                preview.as_any_mut().downcast_mut::<HighlighterPreview>()
                            {
                                highlighter.color = color.0;
                            } else if let Some(shape) =
                                preview.as_any_mut().downcast_mut::<ShapePreview>()
                            {
                                shape.color = color.0;
                            } else if let Some(text) =
                                preview.as_any_mut().downcast_mut::<TextPreview>()
                            {
                                text.color = color.0;
                                if text.has_selection() {
                                    let c = color.0;
                                    text.apply_attr_to_selection(|a| a.color(text_color_rgba(c)));
                                }
                            }
                        }
                        self.viewport.rebuild_display();
                    }
                    EditMessage::Crop => {
                        if self.viewport.active_tool() != Some(ToolKind::Crop) {
                            self.viewport.set_zoom(1.0);
                            self.viewport.set_pan(Vector::ZERO);
                            self.viewport.set_active_tool(Some(ToolKind::Crop));
                            self.crop_ratio = CropRatio::Custom;
                            self.viewport
                                .set_preview(Some(Box::new(CropSelection::new())));
                        }
                    }
                    EditMessage::CropApply => {
                        let fit_region = self
                            .viewport
                            .preview_mut()
                            .and_then(|preview| {
                                preview.as_any_mut().downcast_mut::<CropSelection>()
                            })
                            .map(|sel| sel.region());

                        if let Some(fit_region) = fit_region
                            && let Some(size) = self.viewport.image_size()
                        {
                            let zoom = self.viewport.zoom();
                            let pan = self.viewport.pan();
                            let bounds = self.viewport.last_bounds().get();
                            let fit_scale =
                                (bounds.width / size.width).min(bounds.height / size.height);

                            // default (unzoomed, un-panned) view: zoom is set to exactly 1.0 on reset.
                            let region = if (zoom - 1.0).abs() < f32::EPSILON && pan == Vector::ZERO
                            {
                                fit_region
                            } else {
                                let cx = size.width / 2.0;
                                let cy = size.height / 2.0;
                                Rectangle::new(
                                    Point::new(
                                        fit_region.x / zoom + cx * (1.0 - 1.0 / zoom)
                                            - pan.x / (zoom * fit_scale),
                                        fit_region.y / zoom + cy * (1.0 - 1.0 / zoom)
                                            - pan.y / (zoom * fit_scale),
                                    ),
                                    Size::new(fit_region.width / zoom, fit_region.height / zoom),
                                )
                            };

                            // crop_to_region casts to u32 unclamped; clamp the off-image case.
                            let x = region.x.clamp(0.0, size.width);
                            let y = region.y.clamp(0.0, size.height);
                            let w = region.width.min(size.width - x).max(1.0);
                            let h = region.height.min(size.height - y).max(1.0);
                            let region = Rectangle::new(Point::new(x, y), Size::new(w, h));

                            for op in self.viewport.operations_mut() {
                                op.transform_crop(region);
                            }

                            self.viewport.apply_tool();

                            if let Some(img) = self.viewport.working_image_mut() {
                                *img = crop_to_region(img, region);
                            }
                            self.viewport.rebuild_display();
                            self.viewport.set_zoom(1.0);
                            self.viewport.set_pan(Vector::ZERO);
                        }
                    }
                    EditMessage::CropCancel => {
                        self.viewport.cancel_tool();
                        if let Some(current) = self.nav.current() {
                            self.viewport.revert_all();
                            self.cache.remove_full(current);
                            tasks.push(self.load_full_image(current.clone()));
                        }
                    }
                    EditMessage::CropRatioPopupToggle => {
                        self.crop_ratio_popup = !self.crop_ratio_popup;
                    }
                    EditMessage::CropRatio(ratio) => {
                        let img_size = self.viewport.image_size();
                        if let Some(preview) = self.viewport.preview_mut()
                            && let Some(crop) = preview.as_any_mut().downcast_mut::<CropSelection>()
                            && let Some(size) = img_size
                        {
                            crop.set_ratio(ratio, size);

                            self.crop_ratio = ratio;
                            return self.update(ViewerMessage::Canvas(CanvasMessage::Pan(
                                Default::default(),
                            )));
                        }
                    }
                    EditMessage::RotateLeft => {
                        let bounds = self.viewport.last_bounds().get();
                        let viewport_size = Size::new(bounds.width, bounds.height);
                        let percent = self.viewport.actual_percent(viewport_size);
                        let is_cropping = self.viewport.active_tool() == Some(ToolKind::Crop);
                        // Commit an in-progress annotation (e.g. a text box being edited) so it
                        // rotates with the image instead of being discarded; `apply_tool` is a
                        // no-op (returns false) for an empty preview, which then cancels.
                        if !is_cropping && !self.viewport.apply_tool() {
                            self.viewport.cancel_tool();
                        }
                        let direction = RotateDirection::Left;
                        let image_size = self.viewport.image_size().unwrap_or(Size::ZERO);

                        for op in self.viewport.operations_mut() {
                            op.transform_rotate(direction, image_size);
                        }

                        self.viewport
                            .commit(Box::new(RotateOperation::new(direction)));

                        if let Some(img) = self.viewport.working_image_mut() {
                            *img = img.rotate270();
                        }
                        self.viewport.rebuild_display();
                        self.viewport.set_actual_percent(percent, viewport_size);

                        if is_cropping {
                            let new_size = self.viewport.image_size().unwrap_or(Size::ZERO);
                            if let Some(preview) = self.viewport.preview_mut()
                                && let Some(crop) =
                                    preview.as_any_mut().downcast_mut::<CropSelection>()
                            {
                                crop.activate(self.crop_ratio, new_size);
                                return self.update(ViewerMessage::Canvas(CanvasMessage::Pan(
                                    Default::default(),
                                )));
                            }
                        }
                    }
                    EditMessage::RotateRight => {
                        let bounds = self.viewport.last_bounds().get();
                        let viewport_size = Size::new(bounds.width, bounds.height);
                        let percent = self.viewport.actual_percent(viewport_size);
                        let is_cropping = self.viewport.active_tool() == Some(ToolKind::Crop);
                        // Commit an in-progress annotation (e.g. a text box being edited) so it
                        // rotates with the image instead of being discarded; `apply_tool` is a
                        // no-op (returns false) for an empty preview, which then cancels.
                        if !is_cropping && !self.viewport.apply_tool() {
                            self.viewport.cancel_tool();
                        }
                        let direction = RotateDirection::Right;
                        let image_size = self.viewport.image_size().unwrap_or(Size::ZERO);

                        for op in self.viewport.operations_mut() {
                            op.transform_rotate(direction, image_size);
                        }

                        self.viewport
                            .commit(Box::new(RotateOperation::new(direction)));

                        if let Some(img) = self.viewport.working_image_mut() {
                            *img = img.rotate90();
                        }
                        self.viewport.rebuild_display();
                        self.viewport.set_actual_percent(percent, viewport_size);

                        if is_cropping {
                            let new_size = self.viewport.image_size().unwrap_or(Size::ZERO);
                            if let Some(preview) = self.viewport.preview_mut()
                                && let Some(crop) =
                                    preview.as_any_mut().downcast_mut::<CropSelection>()
                            {
                                crop.activate(self.crop_ratio, new_size);
                                return self.update(ViewerMessage::Canvas(CanvasMessage::Pan(
                                    Default::default(),
                                )));
                            }
                        }
                    }
                    EditMessage::ShapePopupOpen => self.shape_popup = true,
                    EditMessage::ShapePopupClose => self.shape_popup = false,
                    EditMessage::StrokePopupToggle => self.stroke_popup = !self.stroke_popup,
                    EditMessage::ColorPicker(update) => {
                        let was_active = self.color_picker.get_is_active();

                        match &update {
                            AppliedColor => {
                                tasks.push(
                                    self.color_picker
                                        .update::<ViewerMessage>(update)
                                        .map(|_| Action::None),
                                );
                                if let Some(color) = self.color_picker.get_applied_color() {
                                    self.annotate_color = AnnotateColor(color);
                                    self.save_last_color();
                                }
                                if self.color_picker.get_is_active() {
                                    _ = self
                                        .color_picker
                                        .update::<ViewerMessage>(ToggleColorPicker);
                                }
                            }
                            Cancel => {
                                tasks.push(
                                    self.color_picker
                                        .update::<ViewerMessage>(update)
                                        .map(|_| Action::None),
                                );
                                if self.color_picker.get_is_active() {
                                    _ = self
                                        .color_picker
                                        .update::<ViewerMessage>(ToggleColorPicker);
                                }
                            }
                            ToggleColorPicker => {
                                // Closing via toggle - apply the color
                                if was_active
                                    && let Some(color) = self.color_picker.get_applied_color()
                                {
                                    self.annotate_color = AnnotateColor(color);
                                    self.save_last_color();
                                }
                                tasks.push(
                                    self.color_picker
                                        .update::<ViewerMessage>(update)
                                        .map(|_| Action::None),
                                );
                            }
                            ColorPickerUpdate::ActionFinished => {
                                if let Some(color) = self.color_picker.get_applied_color() {
                                    self.annotate_color = AnnotateColor(color);
                                    self.has_custom_color = true;
                                }

                                tasks.push(
                                    self.color_picker
                                        .update::<ViewerMessage>(update)
                                        .map(|_| Action::None),
                                );

                                // ActionFinished auto-closes the picker in the model;
                                // reopen it so the user can keep adjusting until they
                                // are explicitly done.
                                if !self.color_picker.get_is_active() {
                                    _ = self
                                        .color_picker
                                        .update::<ViewerMessage>(ToggleColorPicker);
                                }
                            }
                            _ => {
                                tasks.push(
                                    self.color_picker
                                        .update::<ViewerMessage>(update)
                                        .map(|_| Action::None),
                                );
                            }
                        }

                        if let Some(preview) = self.viewport.preview_mut() {
                            if let Some(text) = preview.as_any_mut().downcast_mut::<TextPreview>() {
                                text.color = self.annotate_color.0;
                                if text.has_selection() {
                                    let c = self.annotate_color.0;
                                    text.apply_attr_to_selection(|a| a.color(text_color_rgba(c)));
                                }
                            } else if let Some(pen) =
                                preview.as_any_mut().downcast_mut::<PenPreview>()
                            {
                                pen.color = self.annotate_color.0;
                            } else if let Some(highlighter) =
                                preview.as_any_mut().downcast_mut::<HighlighterPreview>()
                            {
                                highlighter.color = self.annotate_color.0;
                            } else if let Some(shape) =
                                preview.as_any_mut().downcast_mut::<ShapePreview>()
                            {
                                shape.color = self.annotate_color.0;
                            }
                        }
                        self.viewport.rebuild_display();
                    }
                    EditMessage::ToggleTextFormatMenu => {
                        self.show_text_format_menu = !self.show_text_format_menu;
                    }
                    EditMessage::TextBold => {
                        // if we have an operation, convert to preview, select all, apply change, and then
                        self.text_bold = !self.text_bold;
                        let bold = self.text_bold;

                        if let Some(d) = self
                            .viewport
                            .select_target
                            .and_then(|i| self.viewport.operations_mut().get_mut(i))
                        {
                            if let Some(o) = d.as_any_mut().downcast_mut::<TextOperation>() {
                                let mut p = o.to_preview();
                                p.select_all();
                                p.apply_attr_to_selection(|a| {
                                    a.weight(if bold {
                                        cosmic_text::Weight::BOLD
                                    } else {
                                        cosmic_text::Weight::NORMAL
                                    })
                                });
                                if let Some(committed) = p.commit() {
                                    *d = committed;
                                }
                            }
                        }

                        if let Some(preview) = self.viewport.preview_mut()
                            && let Some(text) = preview.as_any_mut().downcast_mut::<TextPreview>()
                        {
                            if text.has_selection() {
                                text.apply_attr_to_selection(|a| {
                                    a.weight(if bold {
                                        cosmic_text::Weight::BOLD
                                    } else {
                                        cosmic_text::Weight::NORMAL
                                    })
                                });
                            }
                            text.bold = self.text_bold;
                        }
                        self.viewport.rebuild_display();
                        self.sync_text_format_models();
                    }
                    EditMessage::TextItalic => {
                        self.text_italic = !self.text_italic;
                        let italic = self.text_italic;

                        if let Some(d) = self
                            .viewport
                            .select_target
                            .and_then(|i| self.viewport.operations_mut().get_mut(i))
                        {
                            if let Some(o) = d.as_any_mut().downcast_mut::<TextOperation>() {
                                let mut p = o.to_preview();
                                p.select_all();
                                p.apply_attr_to_selection(|a| {
                                    a.style(if italic {
                                        cosmic_text::Style::Italic
                                    } else {
                                        cosmic_text::Style::Normal
                                    })
                                });
                                if let Some(committed) = p.commit() {
                                    *d = committed;
                                }
                            }
                        }

                        if let Some(preview) = self.viewport.preview_mut()
                            && let Some(text) = preview.as_any_mut().downcast_mut::<TextPreview>()
                        {
                            if text.has_selection() {
                                text.apply_attr_to_selection(|a| {
                                    a.style(if italic {
                                        cosmic_text::Style::Italic
                                    } else {
                                        cosmic_text::Style::Normal
                                    })
                                });
                            }
                            text.italic = self.text_italic;
                        }
                        self.viewport.rebuild_display();
                        self.sync_text_format_models();
                    }
                    EditMessage::TextUnderline => {
                        self.text_underline = !self.text_underline;
                        let underline = self.text_underline;

                        if let Some(d) = self
                            .viewport
                            .select_target
                            .and_then(|i| self.viewport.operations_mut().get_mut(i))
                        {
                            if let Some(o) = d.as_any_mut().downcast_mut::<TextOperation>() {
                                let mut p = o.to_preview();
                                p.select_all();
                                p.apply_attr_to_selection(|a| a.metadata(usize::from(underline)));
                                if let Some(committed) = p.commit() {
                                    *d = committed;
                                }
                            }
                        }

                        if let Some(preview) = self.viewport.preview_mut()
                            && let Some(text) = preview.as_any_mut().downcast_mut::<TextPreview>()
                        {
                            if text.has_selection() {
                                text.apply_attr_to_selection(|a| {
                                    a.metadata(usize::from(underline))
                                });
                            }
                            text.underline = self.text_underline;
                        }
                        self.viewport.rebuild_display();
                        self.sync_text_format_models();
                    }
                    EditMessage::TextAlignment(alignment) => {
                        self.text_alignment = alignment;

                        if let Some(d) = self
                            .viewport
                            .select_target
                            .and_then(|i| self.viewport.operations_mut().get_mut(i))
                        {
                            if let Some(o) = d.as_any_mut().downcast_mut::<TextOperation>() {
                                let mut p = o.to_preview();
                                p.set_line_alignment(alignment);
                                if let Some(committed) = p.commit() {
                                    *d = committed;
                                }
                            }
                        }

                        if let Some(preview) = self.viewport.preview_mut()
                            && let Some(text) = preview.as_any_mut().downcast_mut::<TextPreview>()
                        {
                            text.set_line_alignment(alignment);
                        }
                        self.viewport.rebuild_display();
                        self.sync_text_format_models();
                    }
                    EditMessage::TextFontSize(idx) => {
                        if let Some(&size_pt) = FONT_SIZE_PRESETS_PT.get(idx) {
                            let size_px = pt_to_px(size_pt);

                            if let Some(d) = self
                                .viewport
                                .select_target
                                .and_then(|i| self.viewport.operations_mut().get_mut(i))
                            {
                                if let Some(o) = d.as_any_mut().downcast_mut::<TextOperation>() {
                                    let mut p = o.to_preview();
                                    p.select_all();
                                    p.update_font_size(size_px);
                                    if let Some(committed) = p.commit() {
                                        *d = committed;
                                    }
                                }
                            }

                            self.text_font_size = size_px;
                            if let Some(preview) = self.viewport.preview_mut()
                                && let Some(text) =
                                    preview.as_any_mut().downcast_mut::<TextPreview>()
                            {
                                text.update_font_size(size_px);
                            }
                            self.viewport.rebuild_display();
                        }
                    }
                    EditMessage::TextFontFamily(idx) => {
                        self.text_font_index = Some(idx);
                        let fam = self.font_families[idx];
                        self.text_font_family = fam;

                        if let Some(d) = self
                            .viewport
                            .select_target
                            .and_then(|i| self.viewport.operations_mut().get_mut(i))
                        {
                            if let Some(o) = d.as_any_mut().downcast_mut::<TextOperation>() {
                                let mut p = o.to_preview();
                                p.select_all();
                                p.apply_attr_to_selection(|a| {
                                    a.family(cosmic_text::Family::Name(fam))
                                });
                                if let Some(committed) = p.commit() {
                                    *d = committed;
                                }
                            }
                        }

                        if let Some(preview) = self.viewport.preview_mut()
                            && let Some(text) = preview.as_any_mut().downcast_mut::<TextPreview>()
                        {
                            if text.has_selection() {
                                text.apply_attr_to_selection(|a| {
                                    a.family(cosmic_text::Family::Name(fam))
                                });
                            }
                            text.font_family = fam;
                        }
                        self.viewport.rebuild_display();
                    }
                    EditMessage::TextStyleActivated(entity) => {
                        let msg = match self.text_style_model.data::<TextStyle>(entity).copied() {
                            Some(TextStyle::Bold) => Some(EditMessage::TextBold),
                            Some(TextStyle::Italic) => Some(EditMessage::TextItalic),
                            Some(TextStyle::Underline) => Some(EditMessage::TextUnderline),
                            None => None,
                        };

                        if let Some(msg) = msg {
                            return self.update(ViewerMessage::Edit(msg));
                        }
                    }
                    EditMessage::TextAlignActivated(entity) => {
                        if let Some(alignment) =
                            self.text_align_model.data::<Horizontal>(entity).copied()
                        {
                            return self.update(ViewerMessage::Edit(EditMessage::TextAlignment(
                                alignment,
                            )));
                        }
                    }
                    EditMessage::TextCancel => {
                        self.viewport.cancel_tool();
                        self.viewport.select_target = None;
                        self.text_editing = false;
                    }
                    EditMessage::TextApply => {
                        self.viewport.apply_tool();
                        self.viewport.select_target = None;
                        self.text_editing = false;
                    }
                    EditMessage::ToggleMoveMode => {
                        self.viewport.move_mode = !self.viewport.move_mode;
                        self.move_target = None;
                        self.viewport.select_target = None;
                        self.move_start = None;
                    }
                    EditMessage::Undo => {
                        self.viewport.select_target = None;
                        if let Some(op) = self.viewport.undo() {
                            if let Some(rotate) = op.as_any().downcast_ref::<RotateOperation>() {
                                let inverse = rotate.direction.inverse();
                                let image_size = self.viewport.image_size().unwrap_or(Size::ZERO);

                                for op in self.viewport.operations_mut() {
                                    op.transform_rotate(inverse, image_size);
                                }

                                if let Some(img) = self.viewport.working_image_mut() {
                                    *img = match inverse {
                                        RotateDirection::Left => img.rotate270(),
                                        RotateDirection::Right => img.rotate90(),
                                    };
                                }
                                self.rebuild_working_image();
                            } else if let Some(crop) = op.as_any().downcast_ref::<CropOperation>() {
                                let region = crop.region;

                                for op in self.viewport.operations_mut() {
                                    op.transform_crop(Rectangle::new(
                                        Point::new(-region.x, -region.y),
                                        Size::ZERO,
                                    ));
                                }

                                self.rebuild_working_image();

                                // Reset the crop preview to the restored image size
                                if let Some(new_size) = self.viewport.image_size()
                                    && let Some(preview) = self.viewport.preview_mut()
                                    && let Some(selection) =
                                        preview.as_any_mut().downcast_mut::<CropSelection>()
                                {
                                    let ratio = selection.ratio;
                                    selection.activate(ratio, new_size);
                                    return self.update(ViewerMessage::Canvas(CanvasMessage::Pan(
                                        Default::default(),
                                    )));
                                }
                            } else {
                                self.viewport.rebuild_display();
                            }
                        }
                    }
                    EditMessage::Redo => {
                        self.viewport.select_target = None;

                        if let Some(op) = self.viewport.redo() {
                            if let Some(rotate) = op.as_any().downcast_ref::<RotateOperation>() {
                                let direction = rotate.direction;
                                let image_size = self.viewport.image_size().unwrap_or(Size::ZERO);

                                for op in self.viewport.operations_mut() {
                                    op.transform_rotate(direction, image_size);
                                }

                                self.rebuild_working_image();
                            } else if let Some(crop) = op.as_any().downcast_ref::<CropOperation>() {
                                let region = crop.region;

                                for op in self.viewport.operations_mut() {
                                    op.transform_crop(region);
                                }

                                self.rebuild_working_image();
                            } else {
                                self.viewport.rebuild_display();
                            }
                        }
                    }
                    EditMessage::RevertAll => {
                        self.viewport.select_target = None;
                        self.viewport.revert_all()
                    }
                }
            }
            ViewerMessage::Surface(action) => {
                return cosmic::task::message(cosmic::Action::Surface(action));
            }
            ViewerMessage::ShowNavbar(show_navbar) => {
                config_set!(show_navbar, show_navbar);
                if !show_navbar {
                    self.nav_auto_visible = false;
                }
                if self.is_archive_mode() {
                    self.archive_nav_bar_was_active = Some(show_navbar);
                }
            }
            ViewerMessage::PointerMoved(position) => {
                self.update_sidebar_hover(position);
            }
            ViewerMessage::NavScroll(viewport) => {
                self.cur_scroll = Some(viewport);
            }
            ViewerMessage::LaunchUrl(url) => match open::that_detached(&url) {
                Ok(()) => {}
                Err(err) => {
                    tracing::warn!("failed to open {:?}: {}", url, err);
                }
            },
            ViewerMessage::HoverItem(img) => {
                self.hovered_item = img;
            }
        }

        if tasks.is_empty() {
            Task::none()
        } else {
            Task::batch(tasks)
        }
    }

    fn on_app_exit(&mut self) -> Option<Self::Message> {
        Some(ViewerMessage::CloseRequested)
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Self::Message> {
        (self.core().main_window_id() == Some(id)).then_some(ViewerMessage::Quit)
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        let watcher_sub = if self.is_archive_mode() {
            Subscription::none()
        } else {
            crate::watcher::watch_directory(self.nav.dir().map(std::path::Path::to_path_buf))
                .map(ViewerMessage::WatcherEvent)
        };
        let slideshow_sub = if self.slideshow_active {
            iced::time::every(Duration::from_millis(self.page_turn_delay_ms))
                .map(|_| ViewerMessage::SlideshowTick)
        } else {
            Subscription::none()
        };

        Subscription::batch([
            event::listen_with(|event, _status, _id| match event {
                iced::Event::Window(iced::window::Event::Resized(size)) => {
                    Some(ViewerMessage::WindowResized(size))
                }
                iced::Event::Window(iced::window::Event::CloseRequested) => {
                    Some(ViewerMessage::CloseRequested)
                }
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                    Some(ViewerMessage::PointerMoved(position))
                }
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                    iced::mouse::Button::Left,
                )) => Some(ViewerMessage::MainAreaClicked),
                iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key,
                    modifiers,
                    text,
                    ..
                }) => Some(ViewerMessage::KeyPressed(key, modifiers, text)),
                _ => None,
            }),
            watcher_sub,
            slideshow_sub,
        ])
    }
}

// HELPER FUNCTIONS

fn detail_row<'a>(label: String, value: String) -> Element<'a, ViewerMessage> {
    Column::new()
        .push(text::caption(label))
        .push(text::body(value))
        .spacing(2)
        .into()
}

fn friendly_type_name(ext: &str) -> String {
    match ext.to_lowercase().as_str() {
        "jpg" | "jpeg" => "JPEG image",
        "png" => "PNG image",
        "gif" => "GIF image",
        "webp" => "WebP image",
        "bmp" => "BMP image",
        "tiff" | "tif" => "TIFF image",
        "ico" => "ICO image",
        "avif" => "AVIF image",
        "hdr" => "HDR image",
        "jxl" => "JPEG XL image",
        "ppm" => "PPM image",
        "pgm" => "PGM image",
        "pbm" => "PBM image",
        "pnm" => "PNM image",
        "qoi" => "QOI image",
        "ff" | "farbfeld" => "Farbfeld image",
        "svg" => "SVG image",
        "heif" | "heic" => "HEIF image",
        _ => "Image",
    }
    .to_string()
}

// reason: file sizes never approach 2^52 bytes, so f64 represents them exactly.
// reason: crop region is a non-negative, in-bounds pixel rectangle.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn crop_to_region(img: &DynamicImage, region: Rectangle) -> DynamicImage {
    img.crop_imm(
        region.x as u32,
        region.y as u32,
        region.width as u32,
        region.height as u32,
    )
}

// reason: normalized color channels are in 0.0..=1.0, so *255 lands in u8 range.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn text_color_rgba(c: Color) -> cosmic_text::Color {
    cosmic_text::Color::rgba(
        (c.r * 255.0) as u8,
        (c.g * 255.0) as u8,
        (c.b * 255.0) as u8,
        (c.a * 255.0) as u8,
    )
}

#[allow(clippy::cast_precision_loss)]
fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * KB;
    const GB: f64 = 1024.0 * MB;

    let human_readable = if bytes as f64 >= GB {
        format!("{:.1} GB", bytes as f64 / GB)
    } else if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else if bytes as f64 >= KB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{bytes} B")
    };

    format!("{human_readable} ({} bytes)", format_number(bytes))
}

fn format_number(num: u64) -> String {
    let s = num.to_string();
    let mut result = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        if idx > 0 && (s.len() - idx).is_multiple_of(3) {
            result.push(',');
        }

        result.push(ch);
    }
    result
}

fn format_system_time(time: std::time::SystemTime) -> String {
    let date_time: chrono::DateTime<chrono::Local> = time.into();
    date_time.format("%a %d %b %Y %I:%M:%S %p %Z").to_string()
}

// reason: the write guard must live across the whole `.faces()` walk (its single
// use); clippy's auto-merge suggestion can't see through the borrow chain.
#[allow(clippy::significant_drop_tightening)]
fn load_font_families() -> Vec<&'static str> {
    // Scope the write guard so the font-system lock is released before sorting.
    let mut families: Vec<String> = {
        let mut font_sys = font_system().write().expect("Read font system");
        let unique: HashSet<String> = font_sys
            .raw()
            .db()
            .faces()
            .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
            .collect();
        unique.into_iter().collect()
    };

    families.sort();

    families
        .into_iter()
        .map(|name| &*Box::leak(name.into_boxed_str()))
        .collect()
}

// Wallpaper functions

fn is_cosmic_desktop() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_uppercase().contains("COSMIC"))
}

fn get_cosmic_outputs() -> Vec<String> {
    if let Ok(output) = std::process::Command::new("cosmic-randr")
        .arg("list")
        .output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stripped = strip_ansi_codes(&stdout);
        stripped
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.contains("(enabled)") || line.contains("(disabled)") {
                    line.split_whitespace().next().map(String::from)
                } else {
                    None
                }
            })
            .collect()
    } else {
        Vec::new()
    }
}

fn strip_ansi_codes(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            result.push(c);
        }
    }

    result
}

#[cfg(not(target_os = "linux"))]
fn set_wallpaper_portable(path: &std::path::Path) -> Result<(), String> {
    wallpaper::set_from_path(
        path.to_str()
            .ok_or_else(|| "Invalid file path".to_string())?,
    )
    .map_err(|e| format!("Failed to set wallpaper: {e}"))
}

fn set_wallpaper_cosmic_on(path: &std::path::Path, output: Option<&str>) -> Result<(), String> {
    let config_dir = dirs::config_dir()
        .ok_or("Could not find config directory")?
        .join("cosmic/com.system76.CosmicBackground/v1");

    std::fs::create_dir_all(&config_dir)
        .map_err(|e| format!("Failed to create config directory: {e}"))?;

    let path_str = path.to_string_lossy();

    let (config_filename, output_field) = output.map_or_else(
        || ("all".to_string(), "all".to_string()),
        |name| (format!("output.{name}"), name.to_string()),
    );

    let config_path = config_dir.join(&config_filename);

    let same_on_all_path = config_dir.join("same-on-all");
    if let Some(output_name) = output {
        std::fs::write(&same_on_all_path, "false\n")
            .map_err(|e| format!("Failed to write same-on-all: {e}"))?;

        update_backgrounds_list(&config_dir, output_name)?;
    } else {
        std::fs::write(&same_on_all_path, "true\n")
            .map_err(|e| format!("Failed to write same-on-all: {e}"))?;
    }

    let content = if config_path.exists() {
        let existing = std::fs::read_to_string(&config_path)
            .map_err(|e| format!("Failed to read config: {e}"))?;
        update_source_in_config(&existing, &path_str)
    } else {
        format!(
            r#"(
    output: "{output_field}",
    source: Path("{path_str}"),
    filter_by_theme: false,
    rotation_frequency: 300,
    filter_method: Lanczos,
    scaling_mode: Zoom,
    sampling_method: Alphanumeric,
)
"#
        )
    };

    std::fs::write(&config_path, content)
        .map_err(|e| format!("Failed to write config file: {e}"))?;

    add_to_cosmic_settings_custom_images(path)?;

    Ok(())
}

fn add_to_cosmic_settings_custom_images(path: &std::path::Path) -> Result<(), String> {
    let config_dir = dirs::config_dir()
        .ok_or("Could not find config directory")?
        .join("cosmic/com.system76.CosmicSettings.Wallpaper/v1");

    std::fs::create_dir_all(&config_dir)
        .map_err(|e| format!("Failed to create config directory: {e}"))?;

    let custom_images_path = config_dir.join("custom-images");

    let mut custom_images: Vec<PathBuf> = std::fs::read_to_string(&custom_images_path)
        .ok()
        .and_then(|content| parse_path_list(&content))
        .unwrap_or_default();

    let path_buf = path.to_path_buf();
    if !custom_images.contains(&path_buf) {
        custom_images.push(path_buf);
    }

    // Remove any duplicates
    let mut seen = std::collections::HashSet::new();
    custom_images.retain(|p| seen.insert(p.clone()));

    let content = format!(
        "[\n    {},\n]",
        custom_images
            .iter()
            .map(|p| format!("\"{}\"", p.display()))
            .collect::<Vec<_>>()
            .join(",\n    ")
    );
    std::fs::write(&custom_images_path, content)
        .map_err(|e| format!("Failed to write custom-images: {e}"))?;

    Ok(())
}

fn parse_path_list(content: &str) -> Option<Vec<PathBuf>> {
    let trimmed = content.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let inner = &trimmed[1..trimmed.len() - 1];
        Some(
            inner
                .split(',')
                .filter_map(|s| {
                    let s = s.trim().trim_matches('"');
                    if s.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(s))
                    }
                })
                .collect(),
        )
    } else {
        None
    }
}

fn update_backgrounds_list(config_dir: &std::path::Path, output_name: &str) -> Result<(), String> {
    let backgrounds_path = config_dir.join("backgrounds");
    let mut backgrounds: Vec<String> = std::fs::read_to_string(&backgrounds_path)
        .ok()
        .and_then(|content| parse_backgrounds_list(&content))
        .unwrap_or_default();

    if !backgrounds.contains(&output_name.to_string()) {
        backgrounds.push(output_name.to_string());
        let content = format!(
            "[\n    {},\n]",
            backgrounds
                .iter()
                .map(|s| format!("\"{s}\""))
                .collect::<Vec<_>>()
                .join(",\n    ")
        );
        std::fs::write(&backgrounds_path, content)
            .map_err(|e| format!("Failed to write backgrounds: {e}"))?;
    }

    Ok(())
}

fn parse_backgrounds_list(content: &str) -> Option<Vec<String>> {
    let trimmed = content.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let inner = &trimmed[1..trimmed.len() - 1];
        Some(
            inner
                .split(',')
                .filter_map(|s| {
                    let s = s.trim().trim_matches('"');
                    if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    }
                })
                .collect(),
        )
    } else {
        None
    }
}

fn update_source_in_config(existing: &str, new_path: &str) -> String {
    let mut result = String::new();
    let mut skip_until_comma_or_paren = false;

    for line in existing.lines() {
        let trimmed = line.trim();

        if skip_until_comma_or_paren {
            if trimmed.ends_with(',') || trimmed.ends_with(')') {
                skip_until_comma_or_paren = false;
            }
            continue;
        }

        if trimmed.starts_with("source:") {
            writeln!(result, "    source: Path(\"{new_path}\"),")
                .expect("writing to a String is infallible");
            if !trimmed.ends_with(',') && !trimmed.ends_with(')') {
                skip_until_comma_or_paren = true;
            }
        } else {
            result.push_str(line);
            result.push('\n');
        }
    }

    if !existing.ends_with('\n') && result.ends_with('\n') {
        result.pop();
    }

    result
}

/// Override the base Icon appearance with the COSMIC selected-icon-button look when selected:
/// `@selected_color` background + `@accent_text_color` glyph/label. Non-selected = untouched Icon style.
fn apply_selected(mut base: button::Style, selected: bool, t: &Theme) -> button::Style {
    if selected {
        let cosmic = t.cosmic();
        base.background = Some(Background::Color(
            cosmic.icon_button.selected_state_color().into(),
        ));
        base.icon_color = Some(cosmic.accent_text_color().into());
        base.text_color = Some(cosmic.accent_text_color().into());
    }

    base
}

/// Class for a toggle icon button. Delegates to the base `Button::Icon` Catalog for each state
/// so hover/press/focus behave normally and layers the selected look on top.
fn tool_toggle_class(selected: bool) -> theme::Button {
    theme::Button::Custom {
        active: Box::new(move |f, t| {
            apply_selected(
                button::Catalog::active(t, f, selected, &theme::Button::Icon),
                selected,
                t,
            )
        }),
        hovered: Box::new(move |f, t| {
            apply_selected(
                button::Catalog::hovered(t, f, selected, &theme::Button::Icon),
                selected,
                t,
            )
        }),
        pressed: Box::new(move |f, t| {
            apply_selected(
                button::Catalog::pressed(t, f, selected, &theme::Button::Icon),
                selected,
                t,
            )
        }),
        disabled: Box::new(move |t| {
            apply_selected(
                button::Catalog::disabled(t, &theme::Button::Icon),
                selected,
                t,
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        adjust_page_turn_delay, archive_display_request_allowed, archive_list_label,
        archive_sidebar_width, left_sidebar_edge_visible, next_archive_in_directory,
        page_turn_allowed, recycle_log_line, scan_archive_files, scan_folder_entries,
        slideshow_next_index, viewing_position_index, visible_item_scroll_offset,
    };
    use std::{
        fs,
        path::Path,
        time::{Duration, Instant, SystemTime},
    };

    #[test]
    fn number_shortcuts_select_the_requested_viewing_position() {
        assert_eq!(viewing_position_index(100, 1), Some(9));
        assert_eq!(viewing_position_index(100, 9), Some(89));
        assert_eq!(viewing_position_index(1, 5), Some(0));
        assert_eq!(viewing_position_index(0, 5), None);
        assert_eq!(viewing_position_index(10, 0), None);
    }

    #[test]
    fn left_sidebar_hover_only_activates_at_the_left_edge() {
        assert!(left_sidebar_edge_visible(0.0, 1000.0));
        assert!(left_sidebar_edge_visible(100.0, 1000.0));
        assert!(!left_sidebar_edge_visible(101.0, 1000.0));
        assert!(!left_sidebar_edge_visible(900.0, 1000.0));
        assert!(!left_sidebar_edge_visible(899.0, 1000.0));
        assert!(!left_sidebar_edge_visible(-1.0, 1000.0));
        assert!(!left_sidebar_edge_visible(0.0, 0.0));
    }

    #[test]
    fn slideshow_advances_through_images_and_wraps_to_the_first() {
        assert_eq!(slideshow_next_index(None, 0), None);
        assert_eq!(slideshow_next_index(None, 3), Some(0));
        assert_eq!(slideshow_next_index(Some(0), 3), Some(1));
        assert_eq!(slideshow_next_index(Some(2), 3), Some(0));
        assert_eq!(slideshow_next_index(Some(3), 3), Some(0));
    }

    #[test]
    fn scroll_offset_keeps_active_item_inside_the_viewport() {
        assert_eq!(visible_item_scroll_offset(150.0, 50.0, 100.0, 200.0), None);
        assert_eq!(
            visible_item_scroll_offset(60.0, 50.0, 100.0, 200.0),
            Some(60.0)
        );
        assert_eq!(
            visible_item_scroll_offset(350.0, 60.0, 100.0, 300.0),
            Some(110.0)
        );
    }

    #[test]
    fn archive_sidebar_matches_context_drawer_width_constraints() {
        assert_eq!(archive_sidebar_width(None), 344.0);
        assert_eq!(archive_sidebar_width(Some(800.0)), 344.0);
        assert_eq!(archive_sidebar_width(Some(1200.0)), 480.0);
    }

    #[test]
    fn archive_list_labels_use_a_single_line_and_integer_megabytes() {
        assert_eq!(
            archive_list_label(Path::new("photos.zip"), 1_048_575),
            "photos.zip 0MB"
        );
        assert_eq!(
            archive_list_label(Path::new("photos.rar"), 1_048_576),
            "photos.rar 1MB"
        );
    }

    #[test]
    fn recycle_log_marks_recovered_files_on_a_separate_line() {
        assert_eq!(
            recycle_log_line("2026-12-01", "photo.png", false),
            "2026-12-01 photo.png"
        );
        assert_eq!(
            recycle_log_line("2026-12-01", "photo.png", true),
            "2026-12-01 photo.png RECOVERD"
        );
    }

    #[test]
    fn page_turn_delay_changes_in_ten_millisecond_steps() {
        assert_eq!(adjust_page_turn_delay(20, true), 10);
        assert_eq!(adjust_page_turn_delay(10, true), 10);
        assert_eq!(adjust_page_turn_delay(10, false), 20);
        assert_eq!(adjust_page_turn_delay(u64::MAX - 5, false), u64::MAX);
        assert_eq!(adjust_page_turn_delay(u64::MAX, false), u64::MAX);
    }

    #[test]
    fn page_turn_rate_limit_allows_turns_at_ten_milliseconds() {
        let now = Instant::now();
        assert!(page_turn_allowed(
            None,
            now,
            Duration::from_millis(10)
        ));
        assert!(!page_turn_allowed(
            Some(now),
            now + Duration::from_millis(9),
            Duration::from_millis(10)
        ));
        assert!(page_turn_allowed(
            Some(now),
            now + Duration::from_millis(10),
            Duration::from_millis(10)
        ));
    }

    #[test]
    fn archive_page_turns_wait_for_pending_displays_and_minimum_dwell() {
        let now = Instant::now();
        assert!(!archive_display_request_allowed(
            Some(3),
            Some(now - Duration::from_secs(1)),
            false,
            Duration::from_millis(10),
            now
        ));
        assert!(!archive_display_request_allowed(
            None,
            Some(now),
            false,
            Duration::from_millis(10),
            now + Duration::from_millis(9)
        ));
        assert!(archive_display_request_allowed(
            None,
            Some(now),
            false,
            Duration::from_millis(10),
            now + Duration::from_millis(10)
        ));
        assert!(!archive_display_request_allowed(
            None,
            None,
            true,
            Duration::from_millis(10),
            now
        ));
    }

    #[test]
    fn next_archive_skips_hidden_files_and_wraps_in_filename_order() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("system clock is after Unix epoch")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "cosmic-viewer-next-archive-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&directory).expect("create test directory");
        let first = directory.join("a.zip");
        let second = directory.join("b.RAR");
        fs::write(&first, b"first").expect("create first archive");
        fs::write(&second, b"second").expect("create second archive");
        fs::write(directory.join(".hidden.zip"), []).expect("create hidden archive");
        fs::write(directory.join("not-an-archive.txt"), []).expect("create unrelated file");

        assert_eq!(
            next_archive_in_directory(&first, false).expect("scan archive directory"),
            Some(second.clone())
        );
        assert_eq!(
            next_archive_in_directory(&second, false).expect("scan archive directory"),
            Some(first)
        );
        assert_eq!(
            scan_archive_files(&directory, false)
                .expect("list archive files")
                .iter()
                .map(|(path, size)| (path.file_name().unwrap().to_owned(), *size))
                .collect::<Vec<_>>(),
            vec![("a.zip".into(), 5), ("b.RAR".into(), 6),]
        );

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn folder_entries_count_supported_content_and_hide_hidden_folders() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("system clock is after Unix epoch")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "cosmic-viewer-folder-list-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(directory.join("archive-folder/subfolder"))
            .expect("create archive folder");
        fs::create_dir_all(directory.join("image-folder")).expect("create image folder");
        fs::create_dir_all(directory.join("nested-folder/child")).expect("create nested folder");
        fs::create_dir_all(directory.join("empty-folder")).expect("create empty folder");
        fs::create_dir_all(directory.join(".hidden-folder")).expect("create hidden folder");
        fs::write(directory.join("archive-folder/photo.zip"), []).expect("create archive");
        fs::write(directory.join("archive-folder/photo.png"), []).expect("create image");
        fs::write(directory.join("image-folder/a.png"), []).expect("create first image");
        fs::write(directory.join("image-folder/b.jpg"), []).expect("create second image");

        let entries = scan_folder_entries(&directory, false).expect("scan folder entries");
        assert_eq!(
            entries
                .iter()
                .map(|(_, label)| label.as_str())
                .collect::<Vec<_>>(),
            vec![
                "archive-folder(1 archive)",
                "empty-folder(0 items)",
                "image-folder(2 images)",
                "nested-folder(1 sub folder)",
            ]
        );

        fs::remove_dir_all(directory).expect("remove test directory");
    }
}
