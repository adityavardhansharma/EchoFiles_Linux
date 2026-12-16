//! Application state and update loop. The folder views live in `pane.rs`; what the app
//! does to files in `actions.rs`; drives in `drives.rs`; network places in `network.rs`; menus, dialogs, toasts and the
//! command palette in `overlay.rs`; the preview pane in `preview.rs`; the files screen in
//! `view.rs` and Settings in `settings.rs`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use ef_config::{self as config, Scope, Settings};
use ef_core::fmt::DateFormatter;
use ef_core::sort::{SortBy, SortSpec};
use ef_core::volume::{self, FsInfo};
use ef_disks::Volume;
use ef_theme::Palette;
use iced::futures::channel::mpsc;
use iced::keyboard::{self, Key, key::Named};
use iced::{Point, Subscription, Task, window};

use crate::actions::{Again, Clip, Done, FileMsg, Rename, Transfer};
use crate::columns::{ColCache, ColData, Peek};
use crate::drives::{DriveMsg, DriveState};
use crate::file_list::{self, Action};
use crate::folders::Folders;
use crate::indexer::{self, IndexState, RootIndex, Watcher};
use crate::network::{NetMsg, NetState};
use crate::overlay::{Command, Dialog, Menu, MenuFor, Toast, UiMsg};
use crate::pane::{Layout, Loaded, Pane};
use crate::phone::{PhoneMsg, PhoneState};
use crate::preview::PreviewData;
use crate::search::{self, Results};
use crate::settings::{SettingsMsg, SettingsUi};
use crate::style::Icons;
use crate::system::{self, Request};
use crate::thumbs::{self, Pixels, Thumbs};

#[derive(Debug, Clone)]
pub enum Message {
    Loaded {
        generation: u64,
        loaded: Arc<Loaded>,
        order: Arc<Vec<u32>>,
    },
    PaneFs(u64, Option<FsInfo>),
    LoadFailed {
        generation: u64,
        error: String,
    },
    Reordered {
        generation: u64,
        revision: u64,
        order: Arc<Vec<u32>>,
    },
    ShowSkeleton(u64),
    List(u64, Action),
    Navigate(PathBuf),
    OpenTab(PathBuf),
    Back,
    Forward,
    Up,
    Reload,
    ToggleHidden,
    // tabs, panes and layout
    NewTab,
    CloseTab(usize),
    SelectTab(usize),
    CycleTab(bool),
    ToggleDual,
    SwitchPane,
    SetLayout(Layout),
    /// Bigger (+1) or smaller (-1) icons in this folder; 0 goes back to the default size.
    Zoom(i8),
    TogglePreview,
    ToggleSidebar,
    SidebarResize(Option<f32>),
    ShowDrives,
    // search
    Search(String),
    SearchSubmit,
    FocusSearch,
    SetScope(Scope),
    SearchDone {
        generation: u64,
        results: Option<Results>,
    },
    /// The quick filter (Ctrl+F): open it, reaching into subfolders or not.
    OpenFilter(bool),
    SetDeep(bool),
    CloseFilter,
    // column view and folder peeks
    /// A column or peek listing: folder, hidden-files setting, request number, result.
    ColLoaded(PathBuf, bool, u64, Result<Arc<ColData>, String>),
    Column(u64, PathBuf, Action),
    /// Give folders a colour or an icon (`None` puts the usual one back).
    FolderColor(Vec<PathBuf>, Option<&'static str>),
    FolderIcon(Vec<PathBuf>, Option<&'static str>),
    // keyboard and footer
    ToggleHelp,
    ToggleTenxer,
    ToggleFooter,
    TogglePeek,
    ClearClip,
    ResultClick(usize),
    ResultOpen(usize),
    ResultReveal(usize),
    // path bar
    EditPath(bool),
    PathDraft(String),
    PathSubmit,
    PathChecked(String, Result<(PathBuf, bool), String>),
    OpenChecked(PathBuf, bool, Result<(), String>),
    // subsystems
    File(FileMsg),
    Drive(DriveMsg),
    Net(NetMsg),
    Phone(PhoneMsg),
    Cloud(crate::cloud::CloudMsg),
    /// Fold or unfold a sidebar section.
    Fold(crate::view::Fold, bool),
    Ui(UiMsg),
    Thumb(PathBuf, i64, Arc<AtomicBool>, Option<Pixels>),
    Preview(u64, PathBuf, Arc<PreviewData>),
    DismissNotice,
    Escape,
    Key(keyboard::Event),
    Tick,
    Frame(Instant),
    MouseUp,
    MouseMove(Point),
    IndexOpened(u64, Vec<RootIndex>),
    IndexBuilt(u64, Vec<RootIndex>),
    IndexTick,
    FsChanged(indexer::Change),
    Request(Request),
    WindowOpened(window::Id),
    CloseRequested(window::Id),
    WindowClosed(window::Id),
    Settings(SettingsMsg),
    Resized(iced::Size),
    /// Archives, clipboard extras and the other file tools (`tools.rs`).
    Tool(crate::tools::ToolMsg),
}

pub const SEARCH_ID: &str = "search";
pub const PATH_ID: &str = "path";
pub const RENAME_ID: &str = "rename";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Files,
    Settings,
}

struct Bench {
    frames: Vec<f64>,
    last: Option<Instant>,
    started: bool,
}

/// One tab: a pane, or two side by side.
pub struct Tab {
    pub panes: Vec<Pane>,
    pub active: usize,
}

/// Files being dragged inside the window.
pub struct Drag {
    pub paths: Vec<PathBuf>,
    pub is_dir: bool,
    pub from: u64,
    pub at: Point,
}

pub struct App {
    pub(crate) window: Option<window::Id>,
    pub(crate) mode: Mode,
    pub(crate) settings: Settings,
    pub(crate) settings_ui: SettingsUi,
    pub(crate) palette: Palette,
    /// iced's own theme, built from the palette, for widgets drawn with default styles
    /// (scrollbars, text selection): otherwise they use iced's stock blue.
    iced_theme: iced::Theme,
    pub(crate) icons: Icons,
    pub(crate) dates: DateFormatter,
    theme_stamp: Option<SystemTime>,
    pub(crate) palette_rev: u64,
    pub(crate) tabs: Vec<Tab>,
    pub(crate) tab: usize,
    pub(crate) show_hidden: bool,
    pub(crate) volumes: Vec<Volume>,
    /// Cached Linux sidebar places (checked on boot & `$HOME` changes, never `is_dir()` in `view()`).
    pub(crate) places: Vec<(&'static str, &'static str, PathBuf)>,
    /// The `files/` folders of other drives' trashes that hold something (sidebar entries).
    pub(crate) trashes: Vec<PathBuf>,
    /// The `files/` folders of every other drive's trash, empty or not (watched for changes).
    pub(crate) drive_trashes: Vec<PathBuf>,
    pub(crate) root_fs: Option<FsInfo>,
    pub(crate) volume_fs: Vec<Option<FsInfo>>,
    /// When drive free space was last re-read (see `refresh_drive_space`).
    pub(crate) space_checked: Option<Instant>,
    pub(crate) drive_state: HashMap<String, DriveState>,
    pub(crate) net: NetState,
    pub(crate) phone: PhoneState,
    pub(crate) cloud: crate::cloud::CloudState,
    pub(crate) notice: Option<String>,
    bench: Option<Bench>,
    first_frame_logged: bool,
    // index
    pub(crate) index_state: IndexState,
    pub(crate) roots: Vec<RootIndex>,
    pub(crate) index_error: Option<String>,
    pub(crate) index_dirty: Option<Instant>,
    /// Names changed in a watched folder since this moment: rebuild when it has settled,
    /// at most once a minute (a busy Downloads folder must not crawl ~ continuously).
    pub(crate) index_stale: Option<Instant>,
    /// Watched folders whose names changed since the last index update.
    pub(crate) index_changed: Vec<PathBuf>,
    pub(crate) last_index_build: Option<Instant>,
    pub(crate) last_bulk_reload: Option<Instant>,
    watcher: Option<Arc<Watcher>>,
    // files
    pub(crate) clip: Option<Clip>,
    pub(crate) undo: Vec<Done>,
    /// Undone steps Redo (Ctrl+Shift+Z) can do again, newest last.
    pub(crate) redo: Vec<Again>,
    /// Bumped whenever a new action ends the redo history, so a reply from an undo or redo
    /// that started before it can't bring the old history back.
    pub(crate) history: u64,
    /// `history` when the running undo started.
    pub(crate) undo_history: u64,
    pub(crate) undo_busy: bool,
    pub(crate) pending_dialogs: std::collections::VecDeque<crate::overlay::Dialog>,
    pub(crate) index_generation: u64,
    pub(crate) preview_generation: u64,
    pub(crate) rename: Option<Rename>,
    pub(crate) transfers: Vec<Transfer>,
    /// Extractions and other long jobs, shown as cards with a bar.
    pub(crate) jobs: Vec<crate::tools::Job>,
    pub(crate) drag: Option<Drag>,
    pub(crate) sidebar_drag: Option<(f32, f32)>,
    pub(crate) drop_place: Option<PathBuf>,
    // overlays
    pub(crate) menu: Option<Menu>,
    pub(crate) dialog: Option<Dialog>,
    pub(crate) toasts: Vec<Toast>,
    pub(crate) command: Option<Command>,
    pub(crate) path_edit: Option<String>,
    // preview and thumbnails
    pub(crate) thumbs: Thumbs,
    pub(crate) preview: Option<(PathBuf, Arc<PreviewData>)>,
    pub(crate) preview_want: Option<PathBuf>,
    pub(crate) view_modes: HashMap<PathBuf, Layout>,
    /// Sort, icon size, colour and icon per folder.
    pub(crate) folders: Folders,
    /// Listings for column view and folder peeks.
    pub(crate) cols: ColCache,
    pub(crate) peek: Option<Peek>,
    /// The F1 shortcut sheet is open.
    pub(crate) help: bool,
    /// The first key of a 10xer chord (`g`, `c`) and when it was pressed.
    pub(crate) chord: Option<(char, Instant)>,
    /// Recently visited folders, newest last (command palette "Go to").
    pub(crate) recent: Vec<PathBuf>,
    pub(crate) animations: bool,
    pub(crate) mouse: Point,
    pub(crate) modifiers: keyboard::Modifiers,
    pub(crate) window_size: iced::Size,
    /// Background size of the selected folders: (what was measured, totals, cancel).
    pub(crate) sel_size: Option<(Vec<PathBuf>, Arc<ef_core::ops::DirSize>, Arc<AtomicBool>)>,
    /// The selection `sel_size` was last derived from: (pane, listing rev, mode) and its bits.
    /// Messages that leave it unchanged skip rebuilding up to 10,000 folder paths.
    sel_seen: ((u64, u64, bool), Vec<u64>),
    /// Set when an inotify event was throttled during a bulk transfer/job so the next tick
    /// flushes one clean trailing reload instead of dropping the change.
    pub(crate) pending_bulk_reload: bool,
}

/// The palette as an iced theme: accent as primary, so hovered scrollbars and selected
/// text use the Omarchy accent, not iced's blue.
fn iced_theme(p: &Palette) -> iced::Theme {
    use crate::style::color;
    iced::Theme::custom(
        p.name.clone(),
        iced::theme::Palette {
            background: color(p.bg),
            text: color(p.ink),
            primary: color(p.accent),
            success: color(p.success.base),
            warning: color(p.warning.base),
            danger: color(p.danger.base),
        },
    )
}

impl App {
    /// The theme for every window (see [`iced_theme`]).
    pub fn theme(&self, _window: window::Id) -> iced::Theme {
        self.iced_theme.clone()
    }
}

fn scan_places() -> Vec<(&'static str, &'static str, PathBuf)> {
    let home = config::home();
    let candidates = [
        ("home", "Home", home.clone()),
        ("file", "Documents", home.join("Documents")),
        ("download", "Downloads", home.join("Downloads")),
        ("image", "Pictures", home.join("Pictures")),
        ("music", "Music", home.join("Music")),
        ("video", "Videos", home.join("Videos")),
        ("trash", "Trash", ef_core::trash::home_trash().join("files")),
    ];
    candidates.into_iter().filter(|(_, label, path)| *label == "Trash" || path.is_dir()).collect()
}

fn theme_stamp() -> Option<SystemTime> {
    let dir = ef_theme::omarchy_theme_dir()?;
    std::fs::metadata(dir.join("colors.toml")).and_then(|m| m.modified()).ok()
}

/// Stream of folder changes from the watcher thread.
static CHANGES: OnceLock<Mutex<Option<mpsc::UnboundedReceiver<indexer::Change>>>> = OnceLock::new();

fn changes() -> impl iced::futures::Stream<Item = indexer::Change> {
    let rx = CHANGES.get().and_then(|m| m.lock().unwrap().take());
    iced::futures::stream::unfold(rx, |rx| async move {
        use iced::futures::StreamExt;
        let mut rx = rx?;
        let item = rx.next().await?;
        Some((item, Some(rx)))
    })
}

/// Bounded general I/O & UI background worker pool (avoids spawning a fresh OS thread and
/// mimalloc thread-local heap per thumbnail, reorder, preview, or volume scan).
pub(crate) fn io_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = ef_core::hw::logical_cpus().clamp(2, 8);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("ef-io-{i}"))
            .build()
            .expect("io worker pool")
    })
}

/// Run long-blocking or user-interactive work (OAuth sign-in, portal file pickers,
/// archive extract/compress) on a dedicated OS thread so it can never starve [`io_pool`].
pub fn background_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    to: impl Fn(T) -> Message + Send + 'static,
) -> Task<Message> {
    Task::perform(
        async move {
            let (tx, rx) = iced::futures::channel::oneshot::channel();
            std::thread::Builder::new()
                .name("ef-blocking".into())
                .spawn(move || {
                    let _ = tx.send(work());
                })
                .ok();
            rx.await
        },
        move |r| match r {
            Ok(v) => to(v),
            Err(_) => Message::Tick,
        },
    )
}

/// Like [`background_blocking`], but converts thread spawn failure or panic via `on_abort`
/// so tracked UI jobs are always removed even if the worker aborts abnormally.
pub fn background_blocking_fallible<T: Send + 'static, E: Send + 'static>(
    work: impl FnOnce() -> Result<T, E> + Send + 'static,
    on_abort: impl Fn(String) -> E + Send + 'static,
    to: impl Fn(Result<T, E>) -> Message + Send + 'static,
) -> Task<Message> {
    Task::perform(
        async move {
            let (tx, rx) = iced::futures::channel::oneshot::channel();
            let spawn_res = std::thread::Builder::new().name("ef-blocking".into()).spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
                let _ = tx.send(res);
            });
            if let Err(e) = spawn_res {
                return Err(on_abort(format!("Could not start background worker: {e}")));
            }
            match rx.await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err(on_abort("Background task panicked.".into())),
                Err(_) => Err(on_abort("Background task aborted.".into())),
            }
        },
        to,
    )
}

/// Run short blocking work on the bounded worker pool and deliver its result as a message.
pub fn background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    to: impl Fn(T) -> Message + Send + 'static,
) -> Task<Message> {
    Task::perform(
        async move {
            let (tx, rx) = iced::futures::channel::oneshot::channel();
            io_pool().spawn(move || {
                let _ = tx.send(work());
            });
            rx.await
        },
        move |r| match r {
            Ok(v) => to(v),
            Err(_) => Message::Tick,
        },
    )
}

pub fn window_settings() -> window::Settings {
    window::Settings {
        size: iced::Size::new(1280.0, 800.0),
        exit_on_close_request: false,
        // ECHOFILES_APP_ID lets a development build run beside the installed one.
        platform_specific: window::settings::PlatformSpecific {
            application_id: std::env::var("ECHOFILES_APP_ID").unwrap_or_else(|_| "echofiles".into()),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The user's Pictures and Videos folders from `~/.config/user-dirs.dirs` (they are
/// translated on many systems: "Bilder", "Imágenes"…).
fn media_dirs() -> &'static (PathBuf, PathBuf) {
    static DIRS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
    DIRS.get_or_init(|| {
        let home = config::home();
        let text = std::fs::read_to_string(config::config_dir().with_file_name("user-dirs.dirs")).unwrap_or_default();
        let get = |key: &str, fallback: &str| {
            text.lines()
                .find_map(|l| {
                    l.strip_prefix(key)?.strip_prefix('=').map(|v| v.trim().trim_matches('"').replace("$HOME", &home.to_string_lossy()))
                })
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(fallback))
        };
        (get("XDG_PICTURES_DIR", "Pictures"), get("XDG_VIDEOS_DIR", "Videos"))
    })
}

/// A photo or video, by extension.
fn is_media_name(name: &std::ffi::OsStr) -> bool {
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    matches!(
        ext.as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "gif"
            | "webp"
            | "bmp"
            | "heic"
            | "heif"
            | "avif"
            | "tif"
            | "tiff"
            | "jxl"
            | "raw"
            | "dng"
            | "cr2"
            | "nef"
            | "arw"
            | "mp4"
            | "mkv"
            | "mov"
            | "webm"
            | "avi"
            | "m4v"
            | "3gp"
    )
}

/// The order a folder opens in until you pick one: newest first in Downloads, Pictures and
/// Videos (what just arrived is what you came for), by name everywhere else.
pub(crate) fn default_sort(dir: &Path) -> SortSpec {
    let home = config::home();
    let (pictures, videos) = media_dirs();
    if dir == home.join("Downloads") || dir == pictures || dir == videos || dir == home.join("Pictures") || dir == home.join("Videos") {
        SortSpec { by: SortBy::Modified, descending: true, ..SortSpec::default() }
    } else {
        SortSpec::default()
    }
}

fn view_modes_file() -> PathBuf {
    config::state_dir().join("view-modes")
}

fn load_view_modes() -> HashMap<PathBuf, Layout> {
    std::fs::read_to_string(view_modes_file())
        .map(|t| t.lines().filter_map(|l| l.split_once('\t')).filter_map(|(m, p)| Some((PathBuf::from(p), Layout::parse(m)?))).collect())
        .unwrap_or_default()
}

/// Hyprland `animations:enabled = false` turns every EchoFiles animation off too.
fn animations_enabled() -> bool {
    let Ok(out) = std::process::Command::new("hyprctl").args(["-j", "getoption", "animations:enabled"]).output() else { return true };
    !String::from_utf8_lossy(&out.stdout).contains("\"int\": 0")
}

impl App {
    pub fn boot() -> (Self, Task<Message>) {
        let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
        let background_launch = args.iter().any(|a| a == "--background");
        let (settings, settings_error) = match Settings::load() {
            Ok(s) => (s, None),
            Err(e) => (Settings::default(), Some(format!("Couldn't read your settings, so defaults are used: {e}"))),
        };
        let palette = ef_theme::load_active();
        let icons = Icons::new(&palette);
        let bench_dir = std::env::var_os("ECHOFILES_BENCH").map(PathBuf::from);
        let launch = std::env::args_os().skip(1).find(|a| !a.as_encoded_bytes().starts_with(b"--")).map(|a| system::request_for_os(&a));
        let path_arg = match &launch {
            Some(Request::Open(Some(p))) => Some(p.clone()),
            _ => None,
        };
        // A network folder from last time may not be connected now (and asking a gone
        // server can stall), so those start at home.
        let last_any = (settings.general.open_to == config::OpenTo::Last).then(system::last_folder).flatten();
        // A Drive folder opens once its mount is back (if that's quick); until then, home.
        let reopen = last_any.clone().filter(|p| config::is_cloud_path(p));
        let last = last_any.filter(|p| !crate::remote::is_remote(p));
        let start = bench_dir.clone().or(path_arg).or(last).unwrap_or_else(config::home);

        let (tx, rx) = mpsc::unbounded();
        CHANGES.get_or_init(|| Mutex::new(Some(rx)));
        let watcher = Watcher::new(move |c| {
            let _ = tx.unbounded_send(c);
        })
        .map(Arc::new);
        if let Some(w) = &watcher {
            w.watch_landing_folders();
            w.watch_theme();
            w.watch_open(std::slice::from_ref(&start));
        }

        let pane = Pane::new(start.clone(), settings.search.default_scope);
        let mut app = Self {
            window: None,
            mode: if args.iter().any(|a| a == "--settings") { Mode::Settings } else { Mode::Files },
            settings_ui: SettingsUi::new(settings_error),
            iced_theme: iced_theme(&palette),
            palette,
            icons,
            dates: DateFormatter::new(),
            theme_stamp: theme_stamp(),
            palette_rev: 1,
            tabs: vec![Tab { panes: vec![pane], active: 0 }],
            tab: 0,
            show_hidden: settings.general.show_hidden,
            volumes: Vec::new(),
            places: scan_places(),
            trashes: Vec::new(),
            drive_trashes: Vec::new(),
            root_fs: None,
            volume_fs: Vec::new(),
            space_checked: None,
            drive_state: HashMap::new(),
            net: NetState { recent: crate::network::load_recent(), ..Default::default() },
            phone: crate::phone::load_state(),
            cloud: Default::default(),
            notice: None,
            bench: bench_dir.map(|_| Bench { frames: Vec::with_capacity(700), last: None, started: false }),
            first_frame_logged: false,
            index_state: if settings.search.index { IndexState::Opening } else { IndexState::Off },
            roots: Vec::new(),
            index_error: None,
            index_dirty: None,
            index_stale: None,
            index_changed: Vec::new(),
            last_index_build: None,
            last_bulk_reload: None,
            watcher,
            clip: None,
            undo: Vec::new(),
            redo: Vec::new(),
            history: 0,
            undo_history: 0,
            undo_busy: false,
            pending_dialogs: Default::default(),
            index_generation: 0,
            preview_generation: 0,
            rename: None,
            transfers: Vec::new(),
            jobs: Vec::new(),
            drag: None,
            sidebar_drag: None,
            drop_place: None,
            menu: None,
            dialog: None,
            toasts: Vec::new(),
            command: None,
            path_edit: None,
            thumbs: Thumbs::default(),
            preview: None,
            preview_want: None,
            view_modes: load_view_modes(),
            folders: Folders::load(),
            cols: ColCache::default(),
            peek: None,
            help: false,
            chord: None,
            recent: Vec::new(),
            animations: true,
            mouse: Point::ORIGIN,
            modifiers: keyboard::Modifiers::default(),
            window_size: iced::Size::new(1280.0, 800.0),
            sel_size: None,
            sel_seen: Default::default(),
            pending_bulk_reload: false,
            settings,
        };
        let mut tasks = vec![app.load_active(start)];
        tasks.push(background(crate::drives::read_volumes, |r| Message::Drive(DriveMsg::Volumes(r))));
        tasks.push(background(animations_enabled, |on| Message::Drive(DriveMsg::Animations(on))));
        tasks.push(crate::network::boot_tasks());
        app.cloud.reopen = reopen.map(|p| (p, std::time::Instant::now()));
        tasks.push(crate::cloud::boot_tasks(&app.settings));
        crate::phone::start();
        if let Some(Request::Connect(uri)) = launch {
            match ef_net::Address::parse(&uri, ef_net::Protocol::Smb) {
                Ok(address) => tasks.push(app.net_update(NetMsg::Connect { address, save: false })),
                Err(e) => app.toast_error(format!("Can't open {uri}"), e),
            }
        }
        if app.settings.search.index {
            let generation = app.index_generation;
            let cfg = app.settings.search.clone();
            tasks.push(background(move || indexer::open_existing(&cfg), move |roots| Message::IndexOpened(generation, roots)));
        }
        if !background_launch {
            let (_, open) = window::open(window_settings());
            tasks.push(open.map(Message::WindowOpened));
        }
        (app, Task::batch(tasks))
    }

    pub fn title(&self, _window: window::Id) -> String {
        match self.mode {
            Mode::Settings => "Settings — EchoFiles".into(),
            Mode::Files => format!("{} — EchoFiles", self.pane_title(self.pane())),
        }
    }

    /// A pane's name for tabs and the window title; network roots use the name people
    /// gave the place, not GVfs' folder name.
    pub(crate) fn pane_title(&self, pane: &Pane) -> String {
        if !pane.special()
            && let Some(s) = self.phone_storage()
            && pane.location == s
        {
            return self.phone_id().map(|i| self.phone_name(&i)).unwrap_or_else(|| "Phone".into());
        }
        if !pane.special()
            && let Some((m, name)) = self.net_place_at(&pane.location)
            && pane.location == m.root
        {
            return name;
        }
        if !pane.special()
            && let Some((a, root)) = self.cloud_place_at(&pane.location)
            && pane.location == root
        {
            return a.name.clone();
        }
        pane.title()
    }

    // ------------------------------------------------------------------ panes

    pub(crate) fn pane(&self) -> &Pane {
        let t = &self.tabs[self.tab];
        &t.panes[t.active]
    }

    pub(crate) fn pane_mut(&mut self) -> &mut Pane {
        let t = &mut self.tabs[self.tab];
        &mut t.panes[t.active]
    }

    pub(crate) fn pane_by_id(&self, id: u64) -> Option<&Pane> {
        self.tabs.iter().flat_map(|t| t.panes.iter()).find(|p| p.id == id)
    }

    pub(crate) fn pane_by_id_mut(&mut self, id: u64) -> Option<&mut Pane> {
        self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()).find(|p| p.id == id)
    }

    /// The other pane of a split tab.
    pub(crate) fn other_pane(&self) -> Option<&Pane> {
        let t = &self.tabs[self.tab];
        (t.panes.len() == 2).then(|| &t.panes[1 - t.active])
    }

    pub(crate) fn dual(&self) -> bool {
        self.tabs[self.tab].panes.len() == 2
    }

    fn all_panes(&self) -> impl Iterator<Item = &Pane> {
        self.tabs.iter().flat_map(|t| t.panes.iter())
    }

    /// Watch every folder on screen in this tab, columns and peeks included.
    pub(crate) fn watch_visible(&self) {
        if let Some(w) = &self.watcher {
            let mut open: Vec<PathBuf> = self.tabs[self.tab].panes.iter().map(|p| p.location.clone()).collect();
            open.extend(self.cols.shown.iter().filter(|d| !open.contains(d)).cloned().collect::<Vec<_>>());
            // Every drive's trash, so items trashed or emptied by another app update the sidebar.
            open.extend(self.drive_trashes.iter().cloned());
            w.watch_open(&open);
        }
    }

    /// Find the other drives' trashes that hold items. Files trashed on a drive stay on that
    /// drive (`<drive>/.Trash-<uid>`), so each gets its own sidebar entry.
    pub(crate) fn refresh_trashes(&mut self) {
        let all: Vec<PathBuf> = ef_core::trash::drive_trashes().into_iter().map(|t| t.join("files")).collect();
        self.trashes = all.iter().filter(|f| std::fs::read_dir(f).is_ok_and(|mut r| r.next().is_some())).cloned().collect();
        if all != self.drive_trashes {
            self.drive_trashes = all;
            self.watch_visible();
        }
    }

    /// The folder's remembered view, else Settings → Appearance → Folders open as.
    fn layout_for(&self, dir: &Path) -> Layout {
        if let Some(&l) = self.view_modes.get(dir) {
            return l;
        }
        match self.settings.appearance.view {
            config::DefaultView::List => return Layout::List,
            config::DefaultView::Grid => return Layout::Grid,
            config::DefaultView::Columns => return Layout::Columns,
            config::DefaultView::Auto => {}
        }
        let home = config::home();
        let name = dir.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let (pictures_dir, videos_dir) = media_dirs();
        let pictures = dir == pictures_dir
            || dir == videos_dir
            || dir == home.join("Pictures")
            || dir == home.join("Videos")
            || matches!(name.as_str(), "dcim" | "camera" | "screenshots" | "photos" | "wallpapers");
        if pictures { Layout::Grid } else { Layout::List }
    }

    /// Automatic view, after listing: a folder that is mostly photos and videos (at least
    /// 4 files, 60 % of them media) opens as a grid even without a telling name.
    fn auto_grid_by_content(&mut self, generation: u64) {
        if self.settings.appearance.view != config::DefaultView::Auto {
            return;
        }
        let modes = &self.view_modes;
        let Some(pane) = self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()).find(|p| p.generation == generation) else { return };
        if pane.layout != Layout::List || modes.contains_key(&pane.location) {
            return;
        }
        let Some(l) = pane.loaded.as_ref() else { return };
        let (mut files, mut media) = (0usize, 0usize);
        for i in 0..l.listing.len() {
            if l.listing.is_dir(i) {
                continue;
            }
            files += 1;
            if is_media_name(l.listing.name(i)) {
                media += 1;
            }
        }
        if files >= 4 && media * 10 >= files * 6 {
            pane.layout = Layout::Grid;
        }
    }

    /// The default view changed: forget per-folder choices and re-apply it everywhere.
    pub(crate) fn apply_default_view(&mut self) {
        self.view_modes.clear();
        let _ = std::fs::remove_file(view_modes_file());
        let layouts: Vec<(u64, Layout)> = self.all_panes().map(|p| (p.id, self.layout_for(&p.location))).collect();
        for (id, l) in layouts {
            if let Some(p) = self.pane_by_id_mut(id) {
                p.layout = l;
            }
        }
    }

    /// (Re)load the active pane's folder, in the layout, sort and icon size it had.
    pub(crate) fn load_active(&mut self, dir: PathBuf) -> Task<Message> {
        let hidden = self.show_hidden;
        let layout = self.layout_for(&dir);
        let sort = self.folders.sort(&dir).unwrap_or_else(|| default_sort(&dir));
        let zoom = self.folders.zoom(&dir);
        let pane = self.pane_mut();
        pane.layout = layout;
        pane.sort = sort;
        pane.zoom = zoom;
        let t = pane.load(dir, hidden);
        self.watch_visible();
        t
    }

    pub(crate) fn reload_pane(&mut self, id: u64) -> Task<Message> {
        let hidden = self.show_hidden;
        match self.pane_by_id_mut(id) {
            Some(p) => {
                let dir = p.location.clone();
                p.load(dir, hidden)
            }
            None => Task::none(),
        }
    }

    /// Reload every pane showing `dir` (after we changed something there).
    pub(crate) fn refresh(&mut self, dir: &Path) -> Task<Message> {
        self.cols.forget(Some(dir));
        let ids: Vec<u64> = self.all_panes().filter(|p| p.location == dir && !p.special()).map(|p| p.id).collect();
        Task::batch(ids.into_iter().map(|id| self.reload_pane(id)))
    }

    /// Go somewhere new in the active pane: clears the search, which belonged to the old folder.
    pub(crate) fn go(&mut self, dir: PathBuf, record: bool) -> Task<Message> {
        self.mode = Mode::Files;
        self.rename = None;
        self.path_edit = None;
        self.peek = None;
        let pane = self.pane_mut();
        if dir == pane.location && pane.results.is_none() && !pane.special() {
            return Task::none();
        }
        if record && (dir != pane.location || pane.special()) {
            let old = std::mem::replace(&mut pane.location, dir.clone());
            pane.back.push(old);
            pane.forward.clear();
        } else {
            pane.location = dir.clone();
        }
        pane.drives = false;
        pane.shares = None;
        pane.phone = None;
        pane.clear_search();
        self.notice = None;
        self.recent.retain(|p| p != &dir);
        self.recent.push(dir.clone());
        if self.recent.len() > 30 {
            self.recent.remove(0);
        }
        system::save_last_folder(&dir);
        self.load_active(dir)
    }

    pub(crate) fn open_path(&mut self, path: PathBuf) -> Task<Message> {
        let original = path.clone();
        background(
            move || {
                if path.is_dir() {
                    (true, Ok(()))
                } else {
                    (false, crate::system::spawn_detached(std::process::Command::new("xdg-open").arg(&path)).map_err(|e| e.to_string()))
                }
            },
            move |(dir, result)| Message::OpenChecked(original.clone(), dir, result),
        )
    }

    fn open(&mut self, pos: usize) -> Task<Message> {
        let pane = self.pane();
        let (Some(i), Some(l)) = (pane.entry_at(pos), pane.loaded.clone()) else { return Task::none() };
        // A folder in the Trash can't usefully be browsed into and "opened" as a file.
        self.open_path(l.listing.path(i))
    }

    pub(crate) fn everywhere(&self) -> bool {
        self.pane().everywhere()
    }

    pub(crate) fn run_search(&mut self) -> Task<Message> {
        let hidden = self.show_hidden;
        let settings = self.settings.clone();
        let pane = self.pane_mut();
        pane.search_cancel.store(true, Ordering::Relaxed);
        pane.search_generation = crate::pane::next_id();
        let generation = pane.search_generation;
        let mut text = pane.query.trim().to_string();
        if !text.is_empty() && pane.deep && pane.scope == Scope::Folder {
            // The folder filter reaching into subfolders: the same engine, kept to here.
            text.push_str(&format!(" in:\"{}\"", pane.location.display()));
        }
        if text.is_empty() {
            pane.results = None;
            pane.searching = false;
            return Task::none();
        }
        pane.searching = true;
        let cancel = Arc::new(AtomicBool::new(false));
        pane.search_cancel = cancel.clone();
        background(move || search::run(&settings, &text, hidden, &cancel), move |results| Message::SearchDone { generation, results })
    }

    pub(crate) fn check_theme_change(&mut self) {
        let stamp = theme_stamp();
        if stamp != self.theme_stamp {
            self.theme_stamp = stamp;
            self.palette = ef_theme::load_active();
            self.palette_rev = self.palette_rev.wrapping_add(1).max(1);
            self.iced_theme = iced_theme(&self.palette);
            self.icons = Icons::new(&self.palette);
            self.phone_tick();
        }
    }

    /// True only when a transient 1-second timer is actually needed (toasts, index settle,
    /// active pairing/ringing/uploads). At idle, the app drops to a low-frequency timer.
    fn needs_fast_tick(&self) -> bool {
        !self.toasts.is_empty()
            || self.pending_bulk_reload
            || self.index_dirty.is_some()
            || self.index_stale.is_some()
            || self.phone.ringing.is_some()
            || self.phone.dialog.is_some()
            || !self.phone.thumb_wait.is_empty()
            || self.phone.index_scan.is_some()
            || self.phone.away_since.is_some()
            || self.cloud.dialog.is_some()
            || self.cloud.reopen.is_some()
            || self.cloud.status.values().any(|s| s.mounted && s.uploads.pending() > 0)
    }

    /// Toasts, dates, the theme and the phone, then the index's own timers.
    fn on_tick(&mut self) -> Task<Message> {
        self.dates = DateFormatter::new();
        self.check_theme_change();
        self.expire_toasts();
        self.phone_tick();
        let space = self.refresh_drive_space();
        let cloud = self.cloud_tick();
        let bulk_reload = if self.pending_bulk_reload
            && self.last_bulk_reload.is_none_or(|t| t.elapsed() >= Duration::from_millis(350))
        {
            self.pending_bulk_reload = false;
            self.last_bulk_reload = Some(Instant::now());
            let ids: Vec<u64> = self.tabs[self.tab].panes.iter().filter(|p| !p.special()).map(|p| p.id).collect();
            Task::batch(ids.into_iter().map(|id| self.reload_pane(id)))
        } else {
            Task::none()
        };
        Task::batch([space, cloud, bulk_reload, self.index_tick()])
    }

    // ------------------------------------------------------------------ windows

    pub(crate) fn show_window(&mut self) -> Task<Message> {
        match self.window {
            Some(id) => window::gain_focus(id),
            None => {
                let (_, open) = window::open(window_settings());
                open.map(Message::WindowOpened)
            }
        }
    }

    /// Something modal is up: lists don't take keys.
    pub(crate) fn modal(&self) -> bool {
        self.menu.is_some()
            || self.dialog.is_some()
            || self.command.is_some()
            || self.phone.dialog.is_some()
            || self.help
            || self.cloud.dialog.is_some()
    }

    // ------------------------------------------------------------------ thumbnails

    pub(crate) fn start_thumbs(&self, jobs: Vec<thumbs::Job>) -> Task<Message> {
        Task::batch(jobs.into_iter().map(|(p, m, cancel)| {
            let q = p.clone();
            let token = cancel.clone();
            background(move || thumbs::load_cancellable(&q, m, &cancel), move |px| Message::Thumb(p.clone(), m, token.clone(), px))
        }))
    }

    fn want_thumbs(&mut self, pane: u64, first: usize, last: usize) -> Task<Message> {
        let Some(p) = self.pane_by_id(pane) else { return Task::none() };
        let Some(l) = p.loaded.clone() else { return Task::none() };
        if !p.grid() || !l.metadata_ready {
            return Task::none();
        }
        let items: Vec<(PathBuf, i64)> = (first..last.min(p.order.len()))
            .map(|pos| p.order[pos] as usize)
            .filter(|&i| !l.listing.is_dir(i))
            .map(|i| (l.listing.path(i), l.listing.mtime[i]))
            .collect();
        let jobs = self.thumbs.want(items);
        self.start_thumbs(jobs)
    }

    // ------------------------------------------------------------------ update

    pub(crate) fn queue_dialog(&mut self, dialog: crate::overlay::Dialog) {
        if self.dialog.is_none() {
            self.dialog = Some(dialog);
        } else {
            self.pending_dialogs.push_back(dialog);
        }
    }

    pub(crate) fn request_exit(&mut self) -> Task<Message> {
        if crate::actions::busy() || self.undo_busy || !self.jobs.is_empty() || self.transfers.iter().any(|t| t.running()) {
            self.notice = Some("File operations are still running. Wait for them to finish, or cancel them before quitting.".into());
            return Task::none();
        }
        // Pending Drive uploads ask first; then mounts and rclone stop.
        if !self.cloud_before_exit() {
            return Task::none();
        }
        // Replaced files kept for undo are not needed once the session ends.
        for u in self.undo.drain(..) {
            u.undo.discard();
        }
        iced::exit()
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        let skip_sync = matches!(
            message,
            Message::MouseMove(_) | Message::Frame(_) | Message::Thumb(..) | Message::Tick | Message::Resized(_)
        );
        let t = self.handle(message);
        if self.dialog.is_none() {
            self.dialog = self.pending_dialogs.pop_front();
        }
        for tr in &mut self.transfers {
            if tr.running() {
                tr.sample();
            }
        }
        if skip_sync {
            return t;
        }
        let p = self.sync_preview();
        let c = if self.mode == Mode::Files { self.sync_columns() } else { Task::none() };
        self.sync_selection_size();
        Task::batch([t, p, c])
    }

    /// Save the per-folder layouts.
    fn save_view_modes(&self) {
        let text: String = self.view_modes.iter().map(|(p, l)| format!("{}\t{}\n", l.name(), p.display())).collect();
        config::queue_state(view_modes_file(), text.into_bytes());
    }

    /// Count the selected folders' sizes in the background for the status bar.
    fn sync_selection_size(&mut self) {
        let pane = self.pane();
        let key = (pane.id, pane.loaded.as_ref().map_or(0, |l| l.listing.rev), self.mode == Mode::Files);
        if self.sel_seen.0 == key && self.sel_seen.1 == pane.selected {
            return;
        }
        let seen = (key, pane.selected.clone());
        let dirs: Vec<PathBuf> = match pane.loaded.as_ref() {
            Some(l) if self.mode == Mode::Files => pane
                .selected_bits()
                .filter(|&i| i < l.listing.len() && l.listing.is_dir(i))
                .take(10_000)
                .map(|i| l.listing.path(i))
                .collect(),
            _ => Vec::new(),
        };
        self.sel_seen = seen;
        if self.sel_size.as_ref().map(|s| &s.0) == Some(&dirs) || (dirs.is_empty() && self.sel_size.is_none()) {
            return;
        }
        if let Some((_, _, cancel)) = self.sel_size.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if dirs.is_empty() {
            return;
        }
        let size = Arc::new(ef_core::ops::DirSize::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let (s2, c2, d2) = (size.clone(), cancel.clone(), dirs.clone());
        io_pool().spawn(move || ef_core::ops::measure(&d2, &s2, &c2));
        self.sel_size = Some((dirs, size, cancel));
    }

    pub(crate) fn handle(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::OpenChecked(path, dir, result) => {
                if let Err(e) = result {
                    self.toast_error("Couldn't open the file".into(), e);
                }
                if !dir {
                    return Task::none();
                }
                let t = self.go(path, true);
                // Keyboard-first ways in land on the first item, ready for the next key.
                if self.tenxer() || self.pane().layout == Layout::Columns {
                    self.pane_mut().select_first = true;
                }
                t
            }
            Message::PathChecked(raw, result) => {
                if self.path_edit.as_ref() != Some(&raw) {
                    return Task::none();
                }
                match result {
                    Ok((p, true)) => {
                        self.path_edit = None;
                        self.go(p, true)
                    }
                    Ok((p, false)) => {
                        self.path_edit = None;
                        let name = p.file_name().map(|n| n.to_os_string());
                        let task = self.go(p.parent().unwrap_or(Path::new("/")).to_path_buf(), true);
                        self.pane_mut().reveal = name.into_iter().collect();
                        task
                    }
                    Err(e) => {
                        self.toast_error("Can't go there".into(), e);
                        Task::none()
                    }
                }
            }
            Message::Loaded { generation, loaded, order } => {
                let hidden = self.show_hidden;
                let timing = std::env::var_os("ECHOFILES_TIMING").is_some() || self.bench.is_some();
                let Some(pane) = self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()).find(|p| p.generation == generation) else {
                    return Task::none();
                };
                let ready = loaded.metadata_ready;
                if ready && timing {
                    eprintln!(
                        "listing {}: {} entries · names {:.1} ms · sort {:.1} ms · metadata {:.1} ms · first paint {:.1} ms after navigation",
                        loaded.listing.dir.display(),
                        loaded.listing.len(),
                        loaded.names_ms,
                        loaded.sort_ms,
                        loaded.meta_ms,
                        pane.first_paint_ms
                    );
                }
                let dir = loaded.listing.dir.clone();
                pane.apply_loaded(loaded, order);
                let id = pane.id;
                let needs_filter = pane.scope == Scope::Folder && !pane.query.is_empty();
                let t = if needs_filter { pane.reorder(hidden) } else { Task::none() };
                self.auto_grid_by_content(generation);
                self.refresh_cut();
                let r = self.resume_rename(id);
                // Drive folders: which entries are Google Docs (their kind and icon).
                let c = if ready && config::is_cloud_path(&dir) { self.cloud_listed(&dir) } else { Task::none() };
                Task::batch([t, r, c])
            }
            Message::Reordered { generation, revision, order } => {
                if let Some(pane) = self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()).find(|p| p.generation == generation) {
                    if pane.order_revision.load(Ordering::Relaxed) != revision {
                        return Task::none();
                    }
                    pane.set_order(order);
                    // Entries the filter now hides leave the selection: "1 selected" must
                    // never count something that isn't on screen.
                    pane.retain_visible_selection();
                }
                Task::none()
            }
            Message::PaneFs(generation, fs) => {
                if let Some(pane) = self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()).find(|p| p.generation == generation) {
                    pane.fs = fs;
                }
                Task::none()
            }
            Message::LoadFailed { generation, error } => {
                let hidden = self.show_hidden;
                let mut task = Task::none();
                if let Some(pane) = self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()).find(|p| p.generation == generation) {
                    pane.pending = false;
                    pane.skeleton = false;
                    if let Some(prev) = pane.back.pop() {
                        // What's on screen may be the folder that just failed (a reload, a
                        // server that went away): show the one we're back at for real.
                        let shown_failed = pane.loaded.is_some() && pane.location != prev;
                        pane.location = prev.clone();
                        if shown_failed {
                            task = pane.load(prev, hidden);
                        }
                    }
                    // The facts shown belong to where the pane is back at, not the failed place.
                    pane.fs = None;
                    self.notice = Some(error);
                }
                task
            }
            Message::ShowSkeleton(generation) => {
                if let Some(pane) = self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut()).find(|p| p.generation == generation)
                    && pane.pending
                {
                    pane.skeleton = true;
                }
                Task::none()
            }
            Message::List(id, action) => self.list_action(id, action),
            Message::Navigate(dir) => self.go(dir, true),
            Message::OpenTab(dir) => {
                let scope = self.settings.search.default_scope;
                self.tabs.insert(self.tab + 1, Tab { panes: vec![Pane::new(dir.clone(), scope)], active: 0 });
                self.tab += 1;
                self.mode = Mode::Files;
                self.load_active(dir)
            }
            Message::Back => {
                let pane = self.pane_mut();
                match pane.back.pop() {
                    Some(prev) => {
                        let cur = pane.location.clone();
                        pane.forward.push(cur);
                        self.go(prev, false)
                    }
                    None => Task::none(),
                }
            }
            Message::Forward => {
                let pane = self.pane_mut();
                match pane.forward.pop() {
                    Some(next) => {
                        let cur = pane.location.clone();
                        pane.back.push(cur);
                        self.go(next, false)
                    }
                    None => Task::none(),
                }
            }
            Message::Up => match self.pane().location.parent() {
                Some(parent) => {
                    // Leaving a folder selects it in its parent.
                    let name = self.pane().location.file_name().map(|n| n.to_os_string());
                    let parent = parent.to_path_buf();
                    let t = self.go(parent, true);
                    if let Some(n) = name {
                        self.pane_mut().reveal = vec![n];
                    }
                    t
                }
                None => Task::none(),
            },
            Message::Reload => {
                let id = self.pane().id;
                self.cols.forget(None);
                self.reload_pane(id)
            }
            Message::ToggleHidden => {
                self.show_hidden = !self.show_hidden;
                self.cols.clear();
                let hidden = self.show_hidden;
                let mut tasks: Vec<Task<Message>> = self.tabs.iter().flat_map(|t| t.panes.iter()).map(|p| p.reorder(hidden)).collect();
                if self.everywhere() {
                    tasks.push(self.run_search());
                }
                Task::batch(tasks)
            }
            // ---- tabs and layout
            Message::NewTab => {
                let dir = self.pane().location.clone();
                self.handle(Message::OpenTab(dir))
            }
            Message::CloseTab(i) => {
                if self.tabs.len() == 1 {
                    return Task::none();
                }
                self.tabs.remove(i);
                if self.tab >= self.tabs.len() || self.tab > i {
                    self.tab = self.tab.saturating_sub(1).min(self.tabs.len() - 1);
                }
                self.watch_visible();
                Task::none()
            }
            Message::SelectTab(i) => {
                if i < self.tabs.len() && i != self.tab {
                    self.tab = i;
                    self.rename = None;
                    self.mode = Mode::Files;
                    self.watch_visible();
                    // Background tabs aren't watched: catch up on what changed meanwhile.
                    let ids: Vec<u64> = self.tabs[i].panes.iter().filter(|p| !p.special()).map(|p| p.id).collect();
                    return Task::batch(ids.into_iter().map(|id| self.reload_pane(id)));
                }
                Task::none()
            }
            Message::CycleTab(back) => {
                let n = self.tabs.len();
                let i = if back { (self.tab + n - 1) % n } else { (self.tab + 1) % n };
                self.handle(Message::SelectTab(i))
            }
            Message::ToggleDual => {
                self.rename = None;
                let scope = self.settings.search.default_scope;
                let tab = &mut self.tabs[self.tab];
                if tab.panes.len() == 2 {
                    tab.panes.remove(1 - tab.active);
                    tab.active = 0;
                    self.watch_visible();
                    Task::none()
                } else {
                    let dir = tab.panes[0].location.clone();
                    tab.panes.push(Pane::new(dir.clone(), scope));
                    tab.active = 1;
                    self.load_active(dir)
                }
            }
            Message::SwitchPane => {
                let tab = &mut self.tabs[self.tab];
                if tab.panes.len() == 2 {
                    tab.active = 1 - tab.active;
                    self.rename = None;
                }
                Task::none()
            }
            Message::SetLayout(layout) => {
                let pane = self.pane_mut();
                pane.layout = layout;
                let dir = pane.location.clone();
                self.view_modes.insert(dir, layout);
                self.save_view_modes();
                Task::none()
            }
            Message::Zoom(step) => {
                let pane = self.pane_mut();
                if pane.special() {
                    return Task::none();
                }
                let zoom = if step == 0 {
                    crate::folders::DEFAULT_ZOOM
                } else {
                    (pane.zoom as i16 + step as i16).clamp(0, crate::folders::ZOOMS.len() as i16 - 1) as u8
                };
                pane.zoom = zoom;
                let dir = pane.location.clone();
                self.folders.update(&dir, |p| p.zoom = (zoom != crate::folders::DEFAULT_ZOOM).then_some(zoom));
                Task::none()
            }
            Message::TogglePreview => {
                self.settings.appearance.preview = !self.settings.appearance.preview;
                self.persist_settings()
            }
            Message::ToggleSidebar => {
                self.settings.sidebar.hidden = !self.settings.sidebar.hidden;
                self.persist_settings()
            }
            Message::SidebarResize(Some(x)) => {
                // NaN starts a drag at the edge; later values are the pointer's x (the
                // sidebar starts at the window's left edge, so x is the new width).
                if x.is_nan() {
                    let w = self.settings.sidebar.width as f32;
                    self.sidebar_drag = Some((w, w));
                } else if self.sidebar_drag.is_some() {
                    self.settings.sidebar.width = x.clamp(180.0, 360.0) as u16;
                }
                Task::none()
            }
            Message::SidebarResize(None) => {
                if self.sidebar_drag.take().is_some() {
                    return self.persist_settings();
                }
                Task::none()
            }
            Message::ShowDrives => {
                self.mode = Mode::Files;
                let pane = self.pane_mut();
                pane.shares = None;
                pane.phone = None;
                if !pane.drives {
                    pane.drives = true;
                    pane.clear_search();
                }

                background(crate::drives::read_volumes, |r| Message::Drive(DriveMsg::Volumes(r)))
            }
            // ---- search
            m @ (Message::Search(_)
            | Message::OpenFilter(_)
            | Message::CloseFilter
            | Message::SetDeep(_)
            | Message::SearchSubmit
            | Message::SetScope(_)
            | Message::SearchDone { .. }
            | Message::ResultClick(_)
            | Message::ResultOpen(_)
            | Message::ResultReveal(_)
            | Message::FocusSearch
            | Message::EditPath(_)
            | Message::PathDraft(_)
            | Message::PathSubmit) => self.search_update(m),
            Message::ColLoaded(dir, hidden, seq, r) => {
                self.col_loaded(dir, hidden, seq, r);
                Task::none()
            }
            Message::Column(pane, dir, action) => self.column_action(pane, dir, action),
            Message::FolderColor(paths, c) => {
                for p in &paths {
                    self.folders.update(p, |f| f.color = c.map(String::from));
                }
                Task::none()
            }
            Message::FolderIcon(paths, i) => {
                for p in &paths {
                    self.folders.update(p, |f| f.icon = i.map(String::from));
                }
                Task::none()
            }
            Message::ToggleHelp => {
                self.help = !self.help;
                self.menu = None;
                Task::none()
            }
            Message::ToggleTenxer => {
                self.settings.general.keys = if self.tenxer() { config::KeyMode::Standard } else { config::KeyMode::TenXer };
                self.chord = None;
                let on = self.tenxer();
                self.push_toast(
                    crate::overlay::Tone::Accent,
                    if on { "10xer keys on".into() } else { "10xer keys off".into() },
                    Some(if on {
                        "j/k move, h/l go up and open, Space marks. F1 lists them all.".into()
                    } else {
                        "The usual keys are back. Ctrl+Shift+Y turns 10xer on again.".into()
                    }),
                    None,
                );
                self.persist_settings()
            }
            Message::ToggleFooter => {
                self.settings.appearance.footer = !self.settings.appearance.footer;
                self.persist_settings()
            }
            Message::TogglePeek => {
                self.settings.appearance.peek = !self.settings.appearance.peek;
                self.peek = None;
                self.persist_settings()
            }
            Message::ClearClip => {
                self.clip = None;
                self.refresh_cut();
                Task::none()
            }
            Message::File(m) => self.file_update(m),
            Message::Drive(m) => self.drive_update(m),
            Message::Net(m) => self.net_update(m),
            Message::Phone(m) => self.phone_update(m),
            Message::Cloud(m) => self.cloud_update(m),
            Message::Fold(section, open) => {
                match section {
                    crate::view::Fold::Windows => self.settings.sidebar.windows_open = open,
                    crate::view::Fold::Network => self.settings.sidebar.network_open = open,
                    crate::view::Fold::Phone => self.settings.sidebar.phone_open = open,
                    crate::view::Fold::Cloud => self.settings.sidebar.cloud_open = open,
                }
                self.persist_settings()
            }
            Message::Ui(m) => self.ui_update(m),
            Message::Thumb(path, mtime, token, px) => {
                let jobs = self.thumbs.done(path, mtime, &token, px);
                self.start_thumbs(jobs)
            }
            Message::Preview(generation, path, data) => {
                if generation == self.preview_generation && self.preview_want.as_ref() == Some(&path) {
                    self.preview = Some((path, data));
                } else {
                    data.cancel.store(true, Ordering::Relaxed);
                }
                Task::none()
            }
            Message::DismissNotice => {
                self.notice = None;
                Task::none()
            }
            Message::Escape => self.escape(),
            Message::Settings(m) => self.settings_update(m),
            Message::Tool(m) => self.tool_update(m),
            Message::Key(keyboard::Event::KeyPressed { key, modifiers, text, .. }) => self.key(key, modifiers, text),
            Message::Key(keyboard::Event::ModifiersChanged(m)) => {
                self.modifiers = m;
                Task::none()
            }
            Message::Key(_) => Task::none(),
            Message::Resized(size) => {
                self.window_size = size;
                Task::none()
            }
            Message::Tick => self.on_tick(),
            Message::MouseMove(p) => {
                self.mouse = p;
                if let Some(d) = &mut self.drag {
                    d.at = p;
                }
                if self.sidebar_drag.is_some() {
                    return self.handle(Message::SidebarResize(Some(p.x)));
                }
                Task::none()
            }
            Message::MouseUp => {
                let t = if self.sidebar_drag.is_some() { self.handle(Message::SidebarResize(None)) } else { Task::none() };
                // A drop on a list was handled already (widget messages come first); a drop on
                // a sidebar place lands here.
                let place = self.drop_place.take();
                match (self.drag.take(), place) {
                    (Some(d), Some(dest)) if dest == crate::phone_view::drop_target() => {
                        Task::batch([t, self.phone_update(PhoneMsg::SendPaths(d.paths))])
                    }
                    // Dropped on a Trash in the sidebar: trashed, not moved into its folder.
                    (Some(d), Some(dest)) if ef_core::trash::is_trash_files(&dest) => {
                        Task::batch([t, self.file_update(FileMsg::TrashPaths(d.paths))])
                    }
                    (Some(d), Some(dest)) => Task::batch([t, self.drop_paths(d.paths, dest)]),
                    _ => t,
                }
            }
            Message::IndexOpened(generation, roots) => self.on_index_opened(generation, roots),
            Message::IndexBuilt(generation, roots) => self.on_index_built(generation, roots),
            Message::IndexTick => self.safety_net_index(),
            Message::FsChanged(change) => self.on_fs_changed(change),
            Message::Request(req) => {
                if let Request::Open(Some(p)) = &req {
                    let t = self.go(p.clone(), true);
                    return Task::batch([t, self.show_window()]);
                }
                if let Request::Connect(uri) = &req {
                    let t = match ef_net::Address::parse(uri, ef_net::Protocol::Smb) {
                        Ok(a) => self.connect(a, false),
                        Err(e) => {
                            self.toast_error(format!("Can't open {uri}"), e);
                            Task::none()
                        }
                    };
                    return Task::batch([t, self.show_window()]);
                }
                if matches!(req, Request::Settings) {
                    self.mode = Mode::Settings;
                }
                self.show_window()
            }
            Message::WindowOpened(id) => {
                self.window = Some(id);
                Task::none()
            }
            Message::CloseRequested(id) => {
                if self.settings.general.background {
                    // Stay running: index fresh, next window instant, release UI RAM caches.
                    self.window = None;
                    self.purge_hidden_caches();
                    window::close(id)
                } else {
                    self.request_exit()
                }
            }
            Message::WindowClosed(id) => {
                if self.window == Some(id) {
                    self.window = None;
                    self.purge_hidden_caches();
                }
                if self.window.is_none() && !self.settings.general.background {
                    return self.request_exit();
                }
                Task::none()
            }
            Message::Frame(now) => self.frame(now),
        }
    }

    /// Release transient visual caches when hiding the window into daemon mode.
    fn purge_hidden_caches(&mut self) {
        self.thumbs.clear();
        self.cols.forget(None);
        self.preview_want = None;
        if let Some((_, data)) = self.preview.take() {
            data.cancel.store(true, Ordering::Relaxed);
        }
        self.phone.photo_thumbs.clear();
        self.phone.photo_queue.clear();
        // Ask mimalloc to purge unused arenas back to the OS immediately while hidden.
        unsafe extern "C" {
            fn mi_collect(force: bool);
        }
        unsafe { mi_collect(true) };
    }

    /// Save settings changed outside the Settings screen (sidebar, preview).
    pub(crate) fn persist_settings(&self) -> Task<Message> {
        crate::settings::persist(self.settings.clone())
    }

    /// Typed paths: `~/x`, absolute paths, and Windows paths (`D:\Work`) when the drive's
    /// letter is known and it's mounted.
    pub(crate) fn resolve_typed_path(&self, raw: &str) -> Result<PathBuf, String> {
        let b = raw.as_bytes();
        if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
            let letter = (b[0] as char).to_ascii_uppercase();
            let v = self
                .volumes
                .iter()
                .find(|v| v.letter == Some(letter))
                .ok_or(format!("No drive {letter}: is known yet. Mount it once so EchoFiles can learn the letters."))?;
            let mp = v.mount_points.first().ok_or(format!("{letter}: isn't mounted. Click it in the sidebar to mount it."))?;
            let rest = raw[2..].trim_start_matches(['\\', '/']).replace('\\', "/");
            return Ok(Path::new(mp).join(rest));
        }
        let p = config::expand(raw);
        if p.is_absolute() { Ok(p) } else { Ok(self.pane().location.join(p)) }
    }

    pub(crate) fn list_action(&mut self, id: u64, action: Action) -> Task<Message> {
        if let Action::Peek(at) = action {
            return self.peek_at(id, at);
        }
        // Anything done in a pane makes it the active one.
        if let Some(ti) = self.tabs.iter().position(|t| t.panes.iter().any(|p| p.id == id)) {
            let t = &mut self.tabs[ti];
            if let Some(pi) = t.panes.iter().position(|p| p.id == id)
                && t.active != pi
                && self.tab == ti
            {
                t.active = pi;
                if self.rename.as_ref().is_some_and(|r| r.pane != id) {
                    self.rename = None;
                }
            }
        }
        match action {
            Action::Focus => {
                self.menu = None;
                Task::none()
            }
            Action::Cursor { pos, extend, toggle } => {
                let Some(pane) = self.pane_by_id_mut(id) else { return Task::none() };
                if toggle {
                    if let Some(i) = pane.entry_at(pos) {
                        let on = !file_list::is_selected(&pane.selected, i);
                        pane.set_bit(i, on);
                    }
                    pane.cursor = Some(pos);
                    pane.anchor = Some(pos);
                } else if extend {
                    let anchor = pane.anchor.unwrap_or(pos);
                    pane.clear_selection();
                    for p in anchor.min(pos)..=anchor.max(pos) {
                        if let Some(i) = pane.entry_at(p) {
                            pane.set_bit(i, true);
                        }
                    }
                    pane.cursor = Some(pos);
                } else {
                    pane.select_only(pos);
                }
                Task::none()
            }
            Action::Marquee(selected) => {
                if let Some(pane) = self.pane_by_id_mut(id)
                    && selected.len() == pane.selected.len()
                {
                    pane.selected = selected;
                    pane.cursor = None;
                    pane.anchor = None;
                }
                Task::none()
            }
            Action::ClearSelection => {
                if let Some(pane) = self.pane_by_id_mut(id) {
                    pane.clear_selection();
                    pane.cursor = None;
                }
                Task::none()
            }
            Action::SelectAll => {
                if let Some(pane) = self.pane_by_id_mut(id) {
                    pane.select_all();
                }
                Task::none()
            }
            Action::Open(pos) => self.open(pos),
            Action::Sort(by) => {
                let hidden = self.show_hidden;
                let Some(pane) = self.pane_by_id_mut(id) else { return Task::none() };
                if pane.sort.by == by {
                    pane.sort.descending = !pane.sort.descending;
                } else {
                    pane.sort = SortSpec { by, descending: matches!(by, SortBy::Size | SortBy::Modified), ..pane.sort };
                }
                let t = pane.reorder(hidden);
                // Remembered for this folder; the usual order isn't worth a line.
                let (dir, sort) = (pane.location.clone(), pane.sort);
                self.folders.update(&dir, |p| p.sort = (sort != default_sort(&dir)).then_some(sort));
                t
            }
            Action::Context { pos, at } => {
                self.rename = None;
                self.open_menu(MenuFor::Files { pane: id, on_item: pos.is_some() }, at);
                Task::none()
            }
            Action::Middle(pos) => {
                let Some(pane) = self.pane_by_id(id) else { return Task::none() };
                let Some(l) = pane.loaded.clone() else { return Task::none() };
                let Some(i) = pane.entry_at(pos) else { return Task::none() };
                let path = l.listing.path(i);
                if l.listing.is_dir(i) { self.handle(Message::OpenTab(path)) } else { Task::none() }
            }
            Action::DragStart => {
                let Some(pane) = self.pane_by_id(id) else { return Task::none() };
                let paths = pane.targets();
                if !paths.is_empty() {
                    let is_dir = paths.len() == 1 && self.visible_dir(&paths[0]);
                    self.drag = Some(Drag { paths, is_dir, from: id, at: self.mouse });
                }
                Task::none()
            }
            Action::Drop { pos } => {
                let Some(d) = self.drag.take() else { return Task::none() };
                let Some(pane) = self.pane_by_id(id) else { return Task::none() };
                let dest = match pos.and_then(|p| pane.entry_at(p)) {
                    Some(i) => pane.loaded.as_ref().map(|l| l.listing.path(i)).unwrap_or_else(|| pane.location.clone()),
                    None => pane.location.clone(),
                };
                if pos.is_none() && d.from == id {
                    return Task::none(); // dropped back where it came from
                }
                self.drop_paths(d.paths, dest)
            }
            Action::Spring(pos) => {
                let Some(pane) = self.pane_by_id(id) else { return Task::none() };
                let Some(i) = pane.entry_at(pos) else { return Task::none() };
                let Some(path) = pane.loaded.as_ref().map(|l| l.listing.path(i)) else { return Task::none() };
                self.go(path, true)
            }
            Action::EditorBlur => self.file_update(FileMsg::RenameCommit),
            Action::Visible { first, last } => self.want_thumbs(id, first, last),
            Action::Zoom(step) => self.handle(Message::Zoom(step)),
            Action::Peek(_) => Task::none(),
        }
    }

    /// A list reports the pointer resting on a folder (or leaving it).
    fn peek_at(&mut self, pane: u64, at: Option<(usize, iced::Rectangle)>) -> Task<Message> {
        self.peek = at.and_then(|(pos, rect)| {
            let p = self.pane_by_id(pane)?;
            let l = p.loaded.as_ref()?;
            let i = p.entry_at(pos)?;
            Some(Peek { pane, dir: l.listing.path(i), at: rect })
        });
        Task::none()
    }

    fn escape(&mut self) -> Task<Message> {
        self.chord = None;
        self.peek = None;
        if self.help {
            self.help = false;
            return Task::none();
        }
        if self.menu.take().is_some() {
            return Task::none();
        }
        if self.command.take().is_some() {
            return Task::none();
        }
        if let Some(d) = self.dialog.take() {
            return self.dialog_cancelled(d);
        }
        if self.net.form.is_some() {
            return self.net_update(NetMsg::Close);
        }
        if self.cloud.dialog.is_some() {
            return self.cloud_update(crate::cloud::CloudMsg::Close);
        }
        if self.phone.dialog.is_some() {
            return self.phone_update(PhoneMsg::Dialog(false));
        }
        if self.rename.take().is_some() {
            return Task::none();
        }
        if self.path_edit.take().is_some() {
            return Task::none();
        }
        if self.drag.take().is_some() {
            return Task::none();
        }
        if self.mode == Mode::Settings {
            self.mode = Mode::Files;
            return Task::none();
        }
        let hidden = self.show_hidden;
        let pane = self.pane_mut();
        if pane.visual.is_some() || pane.marking {
            pane.visual = None;
            pane.marking = false;
            return Task::none();
        }
        if !pane.query.is_empty() || pane.filter_bar {
            pane.clear_search();
            return pane.reorder(hidden);
        }
        if pane.special() {
            pane.drives = false;
            pane.shares = None;
            pane.phone = None;
            return Task::none();
        }
        pane.clear_selection();
        Task::none()
    }

    fn key(&mut self, key: Key, modifiers: keyboard::Modifiers, text: Option<iced::advanced::graphics::core::SmolStr>) -> Task<Message> {
        let ctrl = modifiers.control();
        let shift = modifiers.shift();
        let alt = modifiers.alt();
        if matches!(key.as_ref(), Key::Character("q")) && ctrl {
            return self.request_exit();
        }
        if self.mode == Mode::Settings {
            return Task::none();
        }
        if matches!(key.as_ref(), Key::Named(Named::F1)) {
            return self.handle(Message::ToggleHelp);
        }
        if self.help {
            return Task::none();
        }
        let tab = |shift: bool| if shift { iced::widget::operation::focus_previous() } else { iced::widget::operation::focus_next() };
        if self.dialog.is_some() {
            return match key.as_ref() {
                Key::Named(Named::Enter) => self.ui_update(UiMsg::DialogDefault),
                Key::Named(Named::Tab) => tab(shift),
                _ => Task::none(),
            };
        }
        if self.phone.dialog.is_some() {
            return match key.as_ref() {
                Key::Named(Named::Enter) if self.phone.code.as_ref().is_some_and(|c| c.2) => self.phone_update(PhoneMsg::AcceptPair),
                Key::Named(Named::Tab) => tab(shift),
                _ => Task::none(),
            };
        }
        if self.net.form.is_some() {
            return match key.as_ref() {
                Key::Named(Named::Enter) => self.net_update(NetMsg::Submit),
                Key::Named(Named::Tab) => tab(shift),
                _ => Task::none(),
            };
        }
        if self.cloud.dialog.is_some() {
            return match key.as_ref() {
                Key::Named(Named::Enter) => self.cloud_enter(),
                Key::Named(Named::Tab) => tab(shift),
                _ => Task::none(),
            };
        }
        if self.command.is_some() {
            return match key.as_ref() {
                Key::Named(Named::ArrowDown) => self.ui_update(UiMsg::CommandMove(1)),
                Key::Named(Named::ArrowUp) => self.ui_update(UiMsg::CommandMove(-1)),
                _ => Task::none(),
            };
        }
        if self.menu.is_some() {
            return match key.as_ref() {
                Key::Named(Named::ArrowDown) => self.ui_update(UiMsg::MenuMove(1)),
                Key::Named(Named::ArrowUp) => self.ui_update(UiMsg::MenuMove(-1)),
                Key::Named(Named::Enter) => self.ui_update(UiMsg::MenuActivate),
                _ => Task::none(),
            };
        }
        if self.everywhere() {
            let n = self.pane().results.as_ref().map_or(0, |r| r.hits.len());
            match key.as_ref() {
                Key::Named(Named::ArrowDown) if n > 0 => {
                    let pane = self.pane_mut();
                    pane.result_cursor = Some(pane.result_cursor.map_or(0, |c| (c + 1).min(n - 1)));
                    return Task::none();
                }
                Key::Named(Named::ArrowUp) if n > 0 => {
                    let pane = self.pane_mut();
                    pane.result_cursor = Some(pane.result_cursor.map_or(0, |c| c.saturating_sub(1)));
                    return Task::none();
                }
                Key::Named(Named::Enter) => {
                    return match self.pane().result_cursor {
                        Some(i) if alt => self.handle(Message::ResultReveal(i)),
                        Some(i) => self.handle(Message::ResultOpen(i)),
                        None => Task::none(),
                    };
                }
                _ => {}
            }
        }
        // 10xer: single letters are commands (Ctrl+D/U/R too).
        if self.tenxer() && !alt && (!ctrl || !shift)
            // With Ctrl the text is a control character: read the key instead.
            && let Some(ch) = match key.as_ref() {
                Key::Character(c) if ctrl => Some(c.to_lowercase()),
                _ if ctrl => None,
                _ => text.as_ref().map(|t| t.to_string()),
            }
            && let Some(t) = self.tenxer_key(&ch, ctrl)
        {
            return t;
        }
        // Column view: → into the folder under the cursor, ← back up.
        if self.pane().layout == Layout::Columns && !self.pane().special() && !self.everywhere() && !alt && !ctrl && !shift {
            match key.as_ref() {
                Key::Named(Named::ArrowRight) => return self.enter_column(),
                Key::Named(Named::ArrowLeft) => return self.handle(Message::Up),
                _ => {}
            }
        }
        let dual = self.dual();
        let f = |m: FileMsg| Message::File(m);
        let msg = match key.as_ref() {
            Key::Named(Named::Backspace) => Some(Message::Up),
            Key::Named(Named::ArrowLeft) if alt => Some(Message::Back),
            Key::Named(Named::ArrowRight) if alt => Some(Message::Forward),
            Key::Named(Named::ArrowUp) if alt => Some(Message::Up),
            Key::Named(Named::Enter) if alt => Some(f(FileMsg::Properties)),
            Key::Named(Named::Enter) if ctrl => Some(f(FileMsg::OpenInTab)),
            Key::Named(Named::F2) => Some(f(FileMsg::StartRename)),
            Key::Named(Named::F3) => Some(Message::ToggleDual),
            Key::Named(Named::F5) if dual => Some(f(FileMsg::ToOther(ef_core::ops::Kind::Copy))),
            Key::Named(Named::F6) if dual => Some(f(FileMsg::ToOther(ef_core::ops::Kind::Move))),
            Key::Named(Named::F5) => Some(Message::Reload),
            Key::Named(Named::Tab) if ctrl => Some(Message::CycleTab(shift)),
            Key::Named(Named::Tab) if dual => Some(Message::SwitchPane),
            Key::Named(Named::Delete) if shift => Some(f(FileMsg::AskDelete)),
            Key::Named(Named::Delete) => Some(f(FileMsg::Trash)),
            Key::Named(Named::Space) => Some(Message::TogglePreview),
            Key::Named(Named::F10) if shift => Some(f(FileMsg::MenuAtCursor)),
            Key::Named(Named::ContextMenu) => Some(f(FileMsg::MenuAtCursor)),
            Key::Character("r") if ctrl => Some(Message::Reload),
            Key::Character("c") if ctrl && shift => Some(f(FileMsg::CopyPath)),
            Key::Character("c") if ctrl => Some(f(FileMsg::Copy)),
            Key::Character("x") if ctrl => Some(f(FileMsg::Cut)),
            Key::Character("v") | Key::Character("V") if ctrl && shift => Some(Message::Tool(crate::tools::ToolMsg::PasteLinks)),
            Key::Character("v") if ctrl => Some(f(FileMsg::Paste)),
            Key::Character("z") | Key::Character("Z") if ctrl && shift => Some(f(FileMsg::Redo)),
            Key::Character("y") | Key::Character("Y") if ctrl && shift => Some(Message::ToggleTenxer),
            Key::Character("y") if ctrl => Some(f(FileMsg::Redo)),
            Key::Character("z") if ctrl => Some(f(FileMsg::Undo)),
            Key::Character("n") | Key::Character("N") if ctrl && shift => Some(f(FileMsg::NewFolder)),
            Key::Character("t") if ctrl => Some(Message::NewTab),
            Key::Character("w") if ctrl => Some(Message::CloseTab(self.tab)),
            Key::Character("k") if ctrl => Some(Message::Ui(UiMsg::OpenCommand)),
            Key::Character("l") if ctrl => Some(Message::EditPath(true)),
            Key::Character("b") if ctrl => Some(Message::ToggleSidebar),
            Key::Character("d") | Key::Character("D") if ctrl && shift => Some(Message::ShowDrives),
            Key::Character("s") | Key::Character("S") if ctrl && shift => Some(Message::Net(NetMsg::Open(None))),
            Key::Character("1") if ctrl => Some(Message::SetLayout(Layout::List)),
            Key::Character("2") if ctrl => Some(Message::SetLayout(Layout::Grid)),
            Key::Character("3") if ctrl => Some(Message::SetLayout(Layout::Columns)),
            Key::Character("=") | Key::Character("+") if ctrl => Some(Message::Zoom(1)),
            Key::Character("-") if ctrl => Some(Message::Zoom(-1)),
            Key::Character("0") if ctrl => Some(Message::Zoom(0)),
            Key::Character(",") if ctrl => Some(Message::Settings(SettingsMsg::Open)),
            Key::Character("f") | Key::Character("F") if ctrl && shift => {
                Some(if self.pane().filter_bar { Message::SetDeep(!self.pane().deep) } else { Message::OpenFilter(true) })
            }
            Key::Character("f") if ctrl => Some(Message::OpenFilter(self.pane().filter_bar && self.pane().deep)),
            Key::Character("/") => Some(Message::FocusSearch),
            Key::Character("h") if ctrl => Some(Message::ToggleHidden),
            Key::Character("i") if ctrl => Some(Message::Tool(crate::tools::ToolMsg::InvertSelection)),
            Key::Character("e") if ctrl => {
                let s = if self.pane().scope == Scope::Folder { Scope::Everywhere } else { Scope::Folder };
                Some(Message::SetScope(s))
            }
            _ => None,
        };
        if let Some(m) = msg {
            return self.handle(m);
        }
        if !ctrl
            && !alt
            && let Some(t) = text.as_ref().filter(|t| t.chars().all(|c| !c.is_control()))
        {
            self.pane_mut().jump_to_prefix(t);
        }
        Task::none()
    }

    fn frame(&mut self, now: Instant) -> Task<Message> {
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            if std::env::var_os("ECHOFILES_TIMING").is_some() || self.bench.is_some() {
                eprintln!("startup: first frame {:.1} ms after process start", crate::since_start_ms());
            }
        }
        let ready = self.pane().loaded.as_ref().is_some_and(|l| l.metadata_ready);
        let n = self.pane().order.len();
        let Some(b) = self.bench.as_mut() else { return Task::none() };
        if !ready || n == 0 {
            return Task::none();
        }
        if !b.started {
            b.started = true;
            b.last = Some(now);
            self.pane_mut().cursor = Some(0);
            return Task::none();
        }
        if let Some(last) = b.last {
            b.frames.push(now.duration_since(last).as_secs_f64() * 1000.0);
        }
        b.last = Some(now);
        let done = b.frames.len() >= 600;
        let frames = done.then(|| b.frames.clone());
        let pane = self.pane_mut();
        pane.cursor = Some((pane.cursor.unwrap_or(0) + 3) % n);
        if let Some(mut f) = frames {
            f.sort_by(|a, b| a.total_cmp(b));
            let pct = |p: f64| f[((f.len() - 1) as f64 * p) as usize];
            let over = f.iter().filter(|&&x| x > 17.5).count();
            eprintln!(
                "scroll bench: {} frames over {} rows · p50 {:.2} ms · p95 {:.2} ms · p99 {:.2} ms · max {:.2} ms · {} frames > 17.5 ms",
                f.len(),
                n,
                pct(0.5),
                pct(0.95),
                pct(0.99),
                f[f.len() - 1],
                over
            );
            return self.request_exit();
        }
        Task::none()
    }

    /// Smooth UI transitions that genuinely need display refresh rate (140–240 ms popups).
    fn animating(&self) -> bool {
        let fresh = |t: Instant, ms: u64| t.elapsed() < Duration::from_millis(ms);
        self.animations
            && (self.menu.as_ref().is_some_and(|m| fresh(m.opened, 150))
                || self.dialog.as_ref().is_some_and(|d| fresh(d.opened(), 190))
                || self.toasts.iter().any(|t| fresh(t.at, 250))
                || self.command.as_ref().is_some_and(|c| fresh(c.opened, 190))
                || self.net.form.as_ref().is_some_and(|f| fresh(f.opened, 190))
                || self.cloud.dialog.as_ref().is_some_and(|d| fresh(d.opened, 190)))
    }

    /// Background progress bars & counters: 8 Hz (125 ms) is smooth without 240fps CPU burn.
    fn progress_polling(&self) -> bool {
        self.transfers.iter().any(|t| t.running())
            || !self.jobs.is_empty()
            || self.preview_counting()
            || self.props_counting()
            || self.sel_size.as_ref().is_some_and(|s| !s.1.done.load(Ordering::Relaxed))
            || self.phone_animating()
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![
            keyboard::listen().map(Message::Key),
            // Esc works even while a text field has focus (it captures other keys).
            iced::event::listen_with(|event, _status, _window| match event {
                iced::Event::Keyboard(keyboard::Event::KeyPressed { key: Key::Named(Named::Escape), .. }) => Some(Message::Escape),
                iced::Event::Mouse(iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left)) => Some(Message::MouseUp),
                _ => None,
            }),
            // Only tick at 1 Hz when transient work (toasts, debounces, uploads, pairing)
            // needs it; otherwise stay quiet (60 s visible, 300 s daemon) to avoid idle GPU
            // frames and CPU wakeups. Theme updates arrive immediately via inotify.
            iced::time::every(Duration::from_secs(if self.needs_fast_tick() {
                1
            } else if self.cloud.status.values().any(|s| s.mounted) {
                15
            } else if self.window.is_some() {
                60
            } else {
                300
            }))
            .map(|_| Message::Tick),
            window::close_requests().map(Message::CloseRequested),
            window::close_events().map(Message::WindowClosed),
            window::resize_events().map(|(_, s)| Message::Resized(s)),
            Subscription::run(system::requests).map(Message::Request),
            Subscription::run(changes).map(Message::FsChanged),
            Subscription::run(crate::drives::prompts).map(|p| Message::Drive(DriveMsg::Prompt(p))),
            Subscription::run(crate::network::events).map(Message::Net),
            Subscription::run(crate::phone::events).map(Message::Phone),
        ];
        if self.drag.is_some() || self.sidebar_drag.is_some() {
            subs.push(iced::event::listen_with(|event, _status, _window| match event {
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => Some(Message::MouseMove(position)),
                _ => None,
            }));
        }
        if self.settings.search.index {
            // A safety net for folders without a watch; watched ones refresh within a minute.
            subs.push(iced::time::every(Duration::from_secs(30 * 60)).map(|_| Message::IndexTick));
        }
        if self.bench.is_some() || !self.first_frame_logged || self.animating() {
            subs.push(window::frames().map(Message::Frame));
        } else if self.window.is_some() && self.progress_polling() {
            subs.push(iced::time::every(Duration::from_millis(125)).map(|_| Message::Frame(Instant::now())));
        }
        Subscription::batch(subs)
    }

    pub fn view(&self, _window: window::Id) -> iced::Element<'_, Message> {
        match self.mode {
            Mode::Files => self.files_view(),
            Mode::Settings => self.settings_view(),
        }
    }

    // ------------------------------------------------------------------ preview data

    /// What the preview pane shows: the cursor item, else the single selected item.
    pub(crate) fn visible_dir(&self, path: &Path) -> bool {
        if self.pane().everywhere() {
            return self.pane().results.as_ref().is_some_and(|r| r.hits.iter().any(|h| h.path == path && h.is_dir));
        }
        let Some(l) = self.pane().loaded.as_ref() else { return false };
        path.parent() == Some(l.listing.dir.as_path())
            && (0..l.listing.len()).any(|i| Some(l.listing.name(i)) == path.file_name() && l.listing.is_dir(i))
    }

    pub(crate) fn preview_target(&self) -> Option<PathBuf> {
        let pane = self.pane();
        if pane.special() {
            return None;
        }
        if pane.everywhere() {
            return pane.targets().into_iter().next();
        }
        let l = pane.loaded.as_ref()?;
        // The first selected entry in display order, without listing them all.
        let i = pane
            .cursor
            .and_then(|c| pane.entry_at(c))
            .or_else(|| pane.order.iter().map(|&i| i as usize).find(|&i| crate::file_list::is_selected(&pane.selected, i)))?;
        Some(l.listing.path(i))
    }

    fn sync_preview(&mut self) -> Task<Message> {
        if !self.settings.appearance.preview || self.mode != Mode::Files {
            self.preview_generation += 1;
            self.preview_want = None;
            if let Some((_, data)) = self.preview.take() {
                data.cancel.store(true, Ordering::Relaxed);
            }
            return Task::none();
        }
        let want = self.preview_target();
        if want == self.preview_want {
            return Task::none();
        }
        self.preview_generation += 1;
        let generation = self.preview_generation;
        self.preview_want = want.clone();
        if let Some((_, d)) = &self.preview {
            d.cancel.store(true, Ordering::Relaxed);
        }
        let Some(path) = want else {
            self.preview = None;
            return Task::none();
        };
        let mut tasks = Vec::new();
        if thumbs::thumbnailable(&path) && self.thumbs.get(&path).is_none() {
            let mtime = self
                .pane()
                .loaded
                .as_ref()
                .filter(|l| path.parent() == Some(l.listing.dir.as_path()))
                .and_then(|l| (0..l.listing.len()).find(|&i| Some(l.listing.name(i)) == path.file_name()).map(|i| l.listing.mtime[i]))
                .unwrap_or(0);
            let jobs = self.thumbs.want(vec![(path.clone(), mtime)]);
            tasks.push(self.start_thumbs(jobs));
        }
        let p = path.clone();
        tasks.push(background(move || Arc::new(crate::preview::gather(&p)), move |d| Message::Preview(generation, path.clone(), d)));
        Task::batch(tasks)
    }
}

/// `volume::fs_info` is re-exported for views that only have a path.
pub fn fs_of(p: &Path) -> Option<FsInfo> {
    volume::fs_info(p)
}
