//! Keyboard-first file manager view.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    actions, anchored, canvas, div, fill, point, prelude::*, px, rgb, rgba, uniform_list, App,
    Bounds, Context, CursorStyle, DispatchPhase, DragMoveEvent, Entity, FocusHandle,
    HitboxBehavior, KeyBinding, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollHandle, ScrollStrategy, UniformListScrollHandle, Window,
};
use notify::Watcher;

use crate::cloud::{self, Mega};
use crate::crypt;
use crate::format::{self, Crumb};
use crate::fsops::{self, Place};
use crate::model::{self, Kind, Listing, SortKey};
use crate::names;
use crate::vpn;
use crate::openers;
use crate::phone::{self, Phone};
use crate::player::{self, ByteSource, Media, SourceFactory};
use crate::playerview::{PlayerEvent, PlayerView};
use crate::preview::{self, Preview};
use crate::props;
use crate::slideshow::{self, Slideshow, SlideshowEvent};
use crate::tasks::{self, Task};
use crate::theme::{self, Palette};
use crate::usage::{self, Measure};

actions!(
    beefile,
    [
        Quit,
        Open,
        GoParent,
        GoHome,
        GoBack,
        GoForward,
        MoveDown,
        MoveUp,
        MoveTop,
        MoveBottom,
        PageDown,
        PageUp,
        ToggleHidden,
        CycleSort,
        ToggleSortDir,
        CycleTheme,
        Refresh,
        Yank,
        Cut,
        Paste,
        PasteEncrypted,
        CopyPath,
        TrashAction,
        DeletePermanent,
        RenameAction,
        NewFile,
        NewDir,
        GoTo,
        Filter,
        ToggleHelp,
        ToggleMark,
        MarkDown,
        MarkUp,
        MarkAll,
        Cancel,
        NewTab,
        OpenInTab,
        CloseTab,
        NextTab,
        PrevTab,
        ShowProperties,
        ToggleUsage,
        TogglePreview,
        PlayInPane,
        ToggleTasks,
        ImportPhone,
        StartSlideshow,
    ]
);

const HELP: &[(&str, &str)] = &[
    ("j  k  ↑  ↓", "Move"),
    ("h  ←  Backspace", "Parent directory"),
    ("l  →  Enter", "Open"),
    ("g g    G", "Top / bottom"),
    ("PgUp  PgDn", "Page"),
    ("[  ]", "Back / forward"),
    ("Ctrl-T", "New tab"),
    ("Ctrl-Enter  Middle-click", "Open folder in a new tab"),
    ("Ctrl-W", "Close tab"),
    ("Ctrl-Tab  Ctrl-PgDn", "Next tab"),
    ("Ctrl-Shift-Tab  Ctrl-PgUp", "Previous tab"),
    ("~", "Home"),
    ("Enter on a file", "Linked app, or xdg-open"),
    ("Enter on a movie", "Play it here, also straight from MEGA"),
    ("Enter on movie.mkv.age", "Play an encrypted movie, asks the password"),
    ("Shift-P", "Play the movie in the preview pane"),
    ("In the player", "Space  ← →  ↑ ↓  m  s  a  f  Esc"),
    ("Space", "Mark and move down"),
    ("Shift-J  Shift-K", "Mark a range"),
    ("Ctrl-A", "Mark or unmark visible files"),
    ("y", "Copy"),
    ("x", "Cut"),
    ("p", "Paste"),
    ("Alt-p", "Paste, asks to encrypt with a password"),
    ("Movies into MEGA", "Encrypted by default. Alt-p, n for plain"),
    ("Drag", "Move onto a folder. Ctrl copies"),
    ("Alt while dropping", "Asks to encrypt the copies (.age)"),
    ("  then  o  /  f", "Other password / forget the saved one"),
    ("Drag over a tab", "Switch to it, then drop"),
    ("Right-click a folder", "Favorite, or open foot or Cursor"),
    ("Right-click a file", "BeeNote for text, or link an app"),
    ("i  Alt-Enter", "Properties"),
    ("v", "Show or hide the preview pane"),
    ("Shift-V", "Slideshow of the photos here, or of the marked ones"),
    ("Y  Ctrl-C", "Copy path"),
    ("d  Delete", "Move to trash"),
    ("Shift-D  Shift-Delete", "Delete permanently"),
    ("r  F2", "Rename"),
    ("n", "New file"),
    ("Shift-N", "New folder"),
    ("/", "Filter"),
    ("Ctrl-L", "Go to path"),
    (".  Ctrl-H", "Show hidden files"),
    ("s    S", "Cycle sort / reverse"),
    ("u", "Disk usage: folder sizes, red is largest"),
    ("t", "Cycle color theme"),
    ("Shift-T", "Tasks: what runs in the background, stop it"),
    ("Shift-I", "iPhone on USB: import its new photos to MEGA"),
    ("Ctrl-R  F5", "Refresh"),
    ("?", "Help"),
    ("Esc", "Cancel, stop a copy, then clear filter"),
    ("q    Ctrl-Q", "Quit"),
];

const ROW_H: f32 = 30.0;

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-q", Quit, None),
        KeyBinding::new("q", Quit, Some("BeeFile")),
        KeyBinding::new("enter", Open, Some("BeeFile")),
        KeyBinding::new("l", Open, Some("BeeFile")),
        KeyBinding::new("right", Open, Some("BeeFile")),
        KeyBinding::new("h", GoParent, Some("BeeFile")),
        KeyBinding::new("left", GoParent, Some("BeeFile")),
        KeyBinding::new("backspace", GoParent, Some("BeeFile")),
        KeyBinding::new("~", GoHome, Some("BeeFile")),
        KeyBinding::new("[", GoBack, Some("BeeFile")),
        KeyBinding::new("]", GoForward, Some("BeeFile")),
        KeyBinding::new("j", MoveDown, Some("BeeFile")),
        KeyBinding::new("down", MoveDown, Some("BeeFile")),
        KeyBinding::new("k", MoveUp, Some("BeeFile")),
        KeyBinding::new("up", MoveUp, Some("BeeFile")),
        KeyBinding::new("g g", MoveTop, Some("BeeFile")),
        KeyBinding::new("home", MoveTop, Some("BeeFile")),
        KeyBinding::new("shift-g", MoveBottom, Some("BeeFile")),
        KeyBinding::new("end", MoveBottom, Some("BeeFile")),
        KeyBinding::new("pagedown", PageDown, Some("BeeFile")),
        KeyBinding::new("ctrl-d", PageDown, Some("BeeFile")),
        KeyBinding::new("pageup", PageUp, Some("BeeFile")),
        KeyBinding::new("ctrl-u", PageUp, Some("BeeFile")),
        KeyBinding::new(".", ToggleHidden, Some("BeeFile")),
        KeyBinding::new("ctrl-h", ToggleHidden, Some("BeeFile")),
        KeyBinding::new("s", CycleSort, Some("BeeFile")),
        KeyBinding::new("shift-s", ToggleSortDir, Some("BeeFile")),
        KeyBinding::new("t", CycleTheme, Some("BeeFile")),
        KeyBinding::new("shift-t", ToggleTasks, Some("BeeFile")),
        KeyBinding::new("shift-v", StartSlideshow, Some("BeeFile")),
        KeyBinding::new("shift-i", ImportPhone, Some("BeeFile")),
        KeyBinding::new("u", ToggleUsage, Some("BeeFile")),
        KeyBinding::new("v", TogglePreview, Some("BeeFile")),
        KeyBinding::new("ctrl-r", Refresh, Some("BeeFile")),
        KeyBinding::new("f5", Refresh, Some("BeeFile")),
        KeyBinding::new("y", Yank, Some("BeeFile")),
        KeyBinding::new("x", Cut, Some("BeeFile")),
        KeyBinding::new("p", Paste, Some("BeeFile")),
        KeyBinding::new("alt-p", PasteEncrypted, Some("BeeFile")),
        KeyBinding::new("shift-p", PlayInPane, Some("BeeFile")),
        KeyBinding::new("shift-y", CopyPath, Some("BeeFile")),
        KeyBinding::new("ctrl-c", CopyPath, Some("BeeFile")),
        KeyBinding::new("d", TrashAction, Some("BeeFile")),
        KeyBinding::new("delete", TrashAction, Some("BeeFile")),
        KeyBinding::new("shift-d", DeletePermanent, Some("BeeFile")),
        KeyBinding::new("shift-delete", DeletePermanent, Some("BeeFile")),
        KeyBinding::new("r", RenameAction, Some("BeeFile")),
        KeyBinding::new("f2", RenameAction, Some("BeeFile")),
        KeyBinding::new("n", NewFile, Some("BeeFile")),
        KeyBinding::new("shift-n", NewDir, Some("BeeFile")),
        KeyBinding::new("ctrl-l", GoTo, Some("BeeFile")),
        KeyBinding::new("/", Filter, Some("BeeFile")),
        KeyBinding::new("?", ToggleHelp, Some("BeeFile")),
        KeyBinding::new("shift-/", ToggleHelp, Some("BeeFile")),
        KeyBinding::new("space", ToggleMark, Some("BeeFile")),
        KeyBinding::new("shift-j", MarkDown, Some("BeeFile")),
        KeyBinding::new("shift-k", MarkUp, Some("BeeFile")),
        KeyBinding::new("ctrl-a", MarkAll, Some("BeeFile")),
        KeyBinding::new("escape", Cancel, Some("BeeFile")),
        KeyBinding::new("ctrl-t", NewTab, Some("BeeFile")),
        KeyBinding::new("ctrl-enter", OpenInTab, Some("BeeFile")),
        KeyBinding::new("ctrl-w", CloseTab, Some("BeeFile")),
        KeyBinding::new("ctrl-tab", NextTab, Some("BeeFile")),
        KeyBinding::new("ctrl-pagedown", NextTab, Some("BeeFile")),
        KeyBinding::new("ctrl-shift-tab", PrevTab, Some("BeeFile")),
        KeyBinding::new("ctrl-pageup", PrevTab, Some("BeeFile")),
        KeyBinding::new("i", ShowProperties, Some("BeeFile")),
        KeyBinding::new("alt-enter", ShowProperties, Some("BeeFile")),
        KeyBinding::new("escape", Cancel, Some("Properties")),
        KeyBinding::new("enter", Cancel, Some("Properties")),
        KeyBinding::new("i", Cancel, Some("Properties")),
        KeyBinding::new("q", Cancel, Some("Properties")),
    ]);
}

#[derive(Clone, Debug)]
enum Clip {
    Copy(Vec<PathBuf>),
    Cut(Vec<PathBuf>),
}

#[derive(Clone, Debug)]
enum PromptKind {
    Filter,
    GoTo,
    Rename { from: PathBuf },
    NewFile,
    NewDir,
    Trash { paths: Vec<PathBuf> },
    Delete { paths: Vec<PathBuf> },
    LinkOpen { path: PathBuf, ext: String },
    MegaEmail,
    MegaPassword { email: String },
    MegaCode { email: String, password: String },
    /// Alt held at a drop or paste: encrypt the copies?
    /// `saved`: a password is saved and `y` uses it.
    EncryptAsk { transfer: Transfer, saved: bool },
    EncryptPassword(Transfer),
    EncryptRepeat { transfer: Transfer, password: String },
    /// A new password was typed: keep it in the keyring?
    EncryptRemember { transfer: Transfer, password: String },
    /// The password of an encrypted movie, to play it.
    PlayPassword { path: PathBuf, full: bool },
    /// Scrambling MEGA names needs a saved password: choose one. Then turn
    /// scrambling on (`turn_on`) and scramble `paths`.
    NamesPassword { paths: Vec<PathBuf>, turn_on: bool },
    NamesRepeat { paths: Vec<PathBuf>, turn_on: bool, password: String },
    /// The MEGA folder for the new photos of an iPhone.
    PhoneImport { phone: Phone, found: phone::Check },
    /// Closing while a file operation runs: stop it and quit? `what` is
    /// the task; `can_stop`: it stops now, else quitting waits for its end.
    Quit { what: String, can_stop: bool },
}

/// A copy or move waiting for the encryption question.
#[derive(Clone, Debug)]
struct Transfer {
    paths: Vec<PathBuf>,
    dest: PathBuf,
    copy: bool,
    /// From the clipboard, rather than a drop.
    paste: bool,
    /// Encrypt the movies only and copy the rest as it is: what a copy to
    /// MEGA does without being asked.
    only_movies: bool,
}

impl PromptKind {
    fn is_confirm(&self) -> bool {
        matches!(self, Self::Trash { .. }
                | Self::Delete { .. }
                | Self::EncryptAsk { .. }
                | Self::EncryptRemember { .. }
                | Self::Quit { .. }
        )
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Filter => "Filter",
            Self::GoTo => "Go to",
            Self::Rename { .. } => "Rename",
            Self::NewFile => "New file",
            Self::NewDir => "New folder",
            Self::Trash { .. } => "Trash",
            Self::Delete { .. } => "Delete",
            Self::LinkOpen { .. } => "Open with",
            Self::MegaEmail => "MEGA email",
            Self::MegaPassword { .. } => "MEGA password",
            Self::MegaCode { .. } => "MEGA 2FA code",
            Self::EncryptAsk { .. } => "Encrypt",
            Self::EncryptRemember { .. } => "Remember",
            Self::EncryptPassword(_) | Self::PlayPassword { .. } => "Password",
            Self::EncryptRepeat { .. } => "Repeat password",
            Self::NamesPassword { .. } => "Name password",
            Self::NamesRepeat { .. } => "Repeat password",
            Self::PhoneImport { .. } => "Import to",
            Self::Quit { .. } => "Quit",
        }
    }
}

#[derive(Clone, Debug)]
struct PromptState {
    kind: PromptKind,
    text: String,
    cursor: usize,
    saved_query: String,
}

impl PromptState {
    fn insert(&mut self, extra: &str) {
        if self.kind.is_confirm() || extra.is_empty() {
            return;
        }
        let cursor = self.cursor.min(self.text.len());
        self.text.insert_str(cursor, extra);
        self.cursor = cursor + extra.len();
    }

    fn backspace(&mut self) {
        if self.kind.is_confirm() || self.cursor == 0 {
            return;
        }
        let prev = prev_boundary(&self.text, self.cursor);
        self.text.replace_range(prev..self.cursor, "");
        self.cursor = prev;
    }

    fn delete_forward(&mut self) {
        if self.kind.is_confirm() || self.cursor >= self.text.len() {
            return;
        }
        let next = next_boundary(&self.text, self.cursor);
        self.text.replace_range(self.cursor..next, "");
    }

    fn move_left(&mut self) {
        self.cursor = prev_boundary(&self.text, self.cursor);
    }

    fn move_right(&mut self) {
        self.cursor = next_boundary(&self.text, self.cursor);
    }

    fn kill_word(&mut self) {
        if self.kind.is_confirm() {
            return;
        }
        let start = simple_word_left(&self.text, self.cursor);
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    fn clear(&mut self) {
        if self.kind.is_confirm() {
            return;
        }
        self.text.clear();
        self.cursor = 0;
    }
}

/// A tab parked in the background. The active tab lives in `Browser`'s own
/// fields; switching tabs swaps them with the parked copy.
struct Tab {
    cwd: PathBuf,
    listing: Listing,
    marks: BTreeSet<PathBuf>,
    scroll: UniformListScrollHandle,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    pending_select: Option<String>,
    free: Option<u64>,
}

impl Tab {
    /// A fresh tab on `cwd` that keeps the hidden and sort settings of `like`.
    fn new(cwd: PathBuf, like: &Listing) -> Self {
        let mut listing = Listing::new(&cwd);
        listing.show_hidden = like.show_hidden;
        listing.sort = like.sort;
        listing.ascending = like.ascending;
        Self {
            cwd,
            listing,
            marks: BTreeSet::new(),
            scroll: UniformListScrollHandle::new(),
            back: Vec::new(),
            forward: Vec::new(),
            pending_select: None,
            free: None,
        }
    }
}

/// Which scrollbar a drag belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScrollBarId {
    Sidebar,
    List,
    Help,
    Preview,
}

/// Grab point for a drag of a scrollbar.
#[derive(Clone, Copy)]
struct ScrollDrag {
    which: ScrollBarId,
    grab_y: Pixels,
    /// `ScrollHandle` offset at the grab. Further down is more negative.
    start_offset: Pixels,
}

pub struct Browser {
    focus: FocusHandle,
    prompt_focus: FocusHandle,
    scroll: UniformListScrollHandle,
    sidebar_scroll: ScrollHandle,
    help_scroll: ScrollHandle,
    scroll_drag: Option<ScrollDrag>,
    cwd: PathBuf,
    home: PathBuf,
    listing: Listing,
    places: Vec<Place>,
    media: Vec<Place>,
    favorites: Vec<PathBuf>,
    favorites_file: PathBuf,
    openers: BTreeMap<String, String>,
    openers_file: PathBuf,
    theme_id: theme::ThemeId,
    palette: Palette,
    theme_label: String,
    theme_file: PathBuf,
    /// Set after an Omarchy palette has been read. Theme switches delete
    /// `colors.toml` for a moment; the last good colors stay up through that.
    omarchy_live: bool,
    theme_watch_tx: async_channel::Sender<()>,
    theme_watcher: Option<notify::RecommendedWatcher>,
    menu: Option<ContextMenu>,
    /// The Properties dialog. It holds focus while open.
    properties: Option<PropsDialog>,
    props_focus: FocusHandle,
    marks: BTreeSet<PathBuf>,
    clipboard: Option<Clip>,
    prompt: Option<PromptState>,
    help: bool,
    /// The Tasks page, in place of the list like help. Shares `help_scroll`.
    tasks_on: bool,
    /// The task of the running `spawn_work`.
    busy_task: Option<Arc<Task>>,
    /// The folder sizing of the current folder, and the flag it stops with.
    usage_task: Option<(Arc<Task>, Arc<AtomicBool>)>,
    /// Jobs of other BeeFile processes (the MCP server), read every second.
    remote_tasks: Vec<tasks::Remote>,
    /// iPhones and iPads on USB, looked for every second.
    phones: Vec<Phone>,
    /// A phone is being opened or read: do not start that twice.
    phone_busy: bool,
    error: Option<String>,
    note: Option<String>,
    busy: bool,
    /// Quit was confirmed: the window closes once the work has stopped.
    quitting: bool,
    /// The running work is a copy, move or transfer that Esc can stop.
    can_cancel: bool,
    /// Local work that reports progress (encryption), for the status bar.
    work_progress: Option<Arc<cloud::Progress>>,
    /// The encryption password saved in the keyring, read at start.
    saved_password: Option<String>,
    free: Option<u64>,
    generation: u64,
    pending_select: Option<String>,
    last_click: Option<(usize, Instant)>,
    /// Paths handed to the compositor when a drag left the window. If they come
    /// back as a drop, BeeFile treats it as its own drag (move, Ctrl copies).
    outgoing_drag: Option<Vec<PathBuf>>,
    /// Set when a prompt key was handled, so the matching list action does not also run.
    ate_key: bool,
    watch_tx: async_channel::Sender<()>,
    watcher: Option<notify::RecommendedWatcher>,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    /// Every tab in order. The entry at `active_tab` is a stale slot: the
    /// active tab's state is in the fields above.
    tabs: Vec<Tab>,
    active_tab: usize,
    /// Disk usage mode: folders get their total size, rows a green-to-red tint.
    usage_on: bool,
    /// Folder sizes already measured, shared by every tab.
    usage_cache: HashMap<PathBuf, Measure>,
    /// Folders queued or being measured for the current folder.
    usage_pending: HashSet<PathBuf>,
    /// Set to stop the walks in flight. Replaced on each new batch.
    usage_cancel: Arc<AtomicBool>,
    /// The preview pane on the right. Saved in `preview_file`.
    preview_on: bool,
    preview_file: PathBuf,
    preview: Option<PreviewState>,
    preview_scroll: ScrollHandle,
    /// Pane widths, saved in `layout_file`. `preview_w` None means about 40%
    /// of the space beside the sidebar.
    sidebar_w: Pixels,
    preview_w: Option<Pixels>,
    layout_file: PathBuf,
    divider_drag: Option<Divider>,
    /// Where a column drag started: mouse x and the column's width then.
    column_drag_from: (Pixels, Pixels),
    /// Widths of the Size and Modified columns, saved in `layout_file`.
    size_col_w: Pixels,
    modified_col_w: Pixels,
    /// MEGA cloud storage. Its folders are `mega:` paths.
    mega: Arc<Mega>,
    /// New names on MEGA are scrambled (names.rs).
    scramble_names: bool,
    /// MEGA only through Mullvad VPN (vpn.rs).
    mega_vpn: bool,
    /// Last MEGA status seen, to report a change once.
    mega_seen: cloud::Status,
    /// Set when MEGA has no saved session: the next render asks for a login.
    pending_mega_login: bool,
    /// Email and password of a login waiting for a 2FA code. Dropped once
    /// the login ends either way.
    mega_login: Option<(String, String)>,
    /// Where to go once a MEGA login finishes.
    mega_goto: Option<PathBuf>,
    /// The movie player. While it is open it fills the window.
    player: Option<Entity<PlayerView>>,
    player_events: Option<gpui::Subscription>,
    /// The slideshow. While it is open it fills the window.
    slideshow: Option<(Entity<Slideshow>, gpui::Subscription)>,
    /// Closed, to free at the next render.
    retired_slideshow: Option<Entity<Slideshow>>,
    /// The movie in the preview pane, and the row it belongs to.
    pane_player: Option<(PathBuf, Entity<PlayerView>)>,
    /// Players to stop at the next render, which has the window they need.
    retired_players: Vec<Entity<PlayerView>>,
    /// Give the keyboard to the player, or back to the list, at the next render.
    focus_player: bool,
    focus_list: bool,
    /// A MEGA movie is being asked for: do not ask twice.
    stream_opening: bool,
    /// An encrypted movie waiting for its password: ask at the next render.
    pending_play_prompt: Option<(PathBuf, bool)>,
    /// Movies bound for MEGA with no saved password: ask for one at the next render.
    pending_encrypt: Option<Transfer>,
    /// The next copy or drop stays plain: "n" was answered to the encrypt question.
    force_plain: bool,
    /// The encrypted bytes of that movie, kept while the password is asked
    /// for, so a second try does not ask MEGA for the file again.
    play_base: Option<(PathBuf, SourceFactory)>,
}

/// Which divider is being dragged.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Divider {
    Sidebar,
    Preview,
    /// The edges between the list's column titles: each widens the column
    /// to its right. Name takes what is left.
    SizeColumn,
    ModifiedColumn,
}

const SIZE_COL_W: f32 = 84.0;
const MODIFIED_COL_W: f32 = 148.0;
const COL_MIN: f32 = 44.0;
const COL_MAX: f32 = 420.0;

const SIDEBAR_W: f32 = 196.0;
const SIDEBAR_MIN: f32 = 120.0;
const SIDEBAR_MAX: f32 = 480.0;
const PREVIEW_MIN: f32 = 220.0;
/// The file list keeps at least this much room for its names.
const LIST_MIN: f32 = 420.0;

/// What the preview pane holds: the row it is for, and its contents once read.
struct PreviewState {
    path: PathBuf,
    modified: Option<std::time::SystemTime>,
    show_hidden: bool,
    /// None while the background read runs.
    data: Option<Preview>,
    /// The file on disk that the preview shows: the path itself, or a
    /// downloaded copy of a MEGA file.
    local: Option<PathBuf>,
}

impl Browser {
    pub fn new(
        cwd: PathBuf,
        select: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (tx, rx) = async_channel::bounded(64);
        let (theme_tx, theme_rx) = async_channel::bounded(8);
        let (mega, mega_rx) = Mega::new();
        let theme_file = theme::theme_file();
        let theme_id = theme::initial_choice(&theme_file);
        let resolved = theme::resolve(theme_id);
        let focus = cx.focus_handle();
        let prompt_focus = cx.focus_handle();
        let props_focus = cx.focus_handle();
        focus.focus(window);
        let listing = Listing::new(&cwd);
        let slot = Tab::new(cwd.clone(), &listing);
        let mut this = Self {
            focus,
            prompt_focus,
            scroll: UniformListScrollHandle::new(),
            sidebar_scroll: ScrollHandle::new(),
            help_scroll: ScrollHandle::new(),
            scroll_drag: None,
            home: fsops::home_dir(),
            cwd,
            listing,
            places: Vec::new(),
            media: Vec::new(),
            favorites: Vec::new(),
            favorites_file: fsops::favorites_file(),
            openers: BTreeMap::new(),
            openers_file: openers::openers_file(),
            theme_id,
            palette: resolved.palette,
            theme_label: resolved.label,
            theme_file,
            omarchy_live: theme_id == theme::ThemeId::Omarchy && resolved.available,
            theme_watch_tx: theme_tx,
            theme_watcher: None,
            menu: None,
            properties: None,
            props_focus,
            marks: BTreeSet::new(),
            clipboard: None,
            prompt: None,
            help: false,
            tasks_on: false,
            busy_task: None,
            usage_task: None,
            remote_tasks: Vec::new(),
            phones: phone::connected(),
            phone_busy: false,
            error: None,
            note: None,
            busy: false,
            quitting: false,
            can_cancel: false,
            work_progress: None,
            saved_password: None,
            free: None,
            generation: 0,
            pending_select: select,
            last_click: None,
            outgoing_drag: None,
            ate_key: false,
            watch_tx: tx,
            watcher: None,
            back: Vec::new(),
            forward: Vec::new(),
            tabs: vec![slot],
            active_tab: 0,
            usage_on: false,
            usage_cache: HashMap::new(),
            usage_pending: HashSet::new(),
            usage_cancel: Arc::new(AtomicBool::new(false)),
            preview_on: true,
            preview_file: fsops::config_dir().join("preview"),
            preview: None,
            preview_scroll: ScrollHandle::new(),
            sidebar_w: px(SIDEBAR_W),
            preview_w: None,
            layout_file: fsops::config_dir().join("layout"),
            divider_drag: None,
            column_drag_from: (px(0.), px(0.)),
            size_col_w: px(SIZE_COL_W),
            modified_col_w: px(MODIFIED_COL_W),
            mega: Arc::new(mega),
            scramble_names: names::scramble_on(),
            mega_vpn: vpn::enabled(),
            mega_seen: cloud::Status::Off { saved: false },
            pending_mega_login: false,
            mega_login: None,
            mega_goto: None,
            player: None,
            player_events: None,
            slideshow: None,
            retired_slideshow: None,
            pane_player: None,
            retired_players: Vec::new(),
            focus_player: false,
            focus_list: false,
            stream_opening: false,
            pending_play_prompt: None,
            pending_encrypt: None,
            force_plain: false,
            play_base: None,
        };
        this.mega_seen = this.mega.status();
        this.spawn_mega_poll(mega_rx, cx);
        this.load_saved_password(cx);
        this.read_layout();
        this.preview_on = std::fs::read_to_string(&this.preview_file)
            .map(|text| text.trim() != "off")
            .unwrap_or(true);
        this.refresh_places();
        this.favorites = fsops::read_favorites(&this.favorites_file);
        this.openers = openers::read_openers(&this.openers_file);
        this.spawn_poll(rx, cx);
        this.spawn_theme_poll(theme_rx, cx);
        this.spawn_tasks_poll(cx);
        this.arm_watcher();
        this.arm_theme_watcher();
        this.set_title(window);
        // The window's close button, or the compositor's close key, asks
        // first while a copy or transfer runs: closing would cut it off.
        let browser = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            browser
                .update(cx, |this, cx| this.may_close(window, cx))
                .unwrap_or(true)
        });
        this.reload(cx, false);
        this
    }

    fn typing(&self) -> bool {
        self.prompt.is_some() || self.ate_key
    }

    fn set_title(&self, window: &mut Window) {
        let shown = format::display_path(&self.cwd, &self.home);
        window.set_window_title(&format!("BeeFile {} — {shown}", crate::version::label()));
    }

    fn refresh_places(&mut self) {
        let (places, media) = fsops::places();
        self.places = places;
        self.media = media;
    }

    fn spawn_poll(&mut self, rx: async_channel::Receiver<()>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            if rx.recv().await.is_err() {
                break;
            }
            let executor = cx.background_executor().clone();
            executor
                .spawn(async { std::thread::sleep(Duration::from_millis(80)) })
                .await;
            while rx.try_recv().is_ok() {}
            let alive = this.update(cx, |this, cx| {
                this.reload(cx, true);
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();
    }

    /// Every second: read the MCP server's jobs, look for a phone on USB and
    /// keep the folder sizing task current. Redraws when the Tasks page is open or the count changed.
    fn spawn_tasks_poll(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let (remote, phones) = cx
                .background_executor()
                .spawn(async { (tasks::read_remote(), phone::connected()) })
                .await;
            let alive = this.update(cx, |this, cx| {
                let before = this.running_tasks();
                let changed = remote != this.remote_tasks || phones != this.phones;
                if let Some(new) = phones.iter().find(|phone| !this.phones.contains(phone)) {
                    this.note = Some(format!("{} connected. Shift-I imports its new photos to MEGA", new.name));
                }
                this.phones = phones;
                this.remote_tasks = remote;
                this.sync_usage_task();
                if this.tasks_on || changed || before != this.running_tasks() {
                    cx.notify();
                }
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();
    }

    /// Open the phone's photos as a folder.
    fn open_phone(&mut self, phone: Phone, window: &mut Window, cx: &mut Context<Self>) {
        self.with_phone(phone, "Opening", phone::mount, window, cx, |this, _, root, window, cx| {
            this.note = None;
            this.navigate(root.join("DCIM"), true, None, window, cx);
        });
    }

    /// Count the new photos, then ask where on MEGA they go.
    fn import_phone(&mut self, _: &ImportPhone, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        match self.phones.first().cloned() {
            Some(phone) => self.import_from(phone, window, cx),
            None => {
                self.note = None;
                self.error = Some("No iPhone on USB. Plug it in and unlock it.".into());
                cx.notify();
            }
        }
    }

    fn phone_importing(&self) -> bool {
        self.remote_tasks.iter().any(|job| job.id == phone::JOB && job.is_running())
    }

    fn import_from(&mut self, phone: Phone, window: &mut Window, cx: &mut Context<Self>) {
        if self.phone_importing() {
            self.open_tasks(true, cx);
            return;
        }
        // The import uses the saved MEGA session: log in here first.
        if self.mega.status() == (cloud::Status::Off { saved: false }) {
            self.mega_ready(&cloud::root(), cx);
            return;
        }
        self.with_phone(phone, "Looking for new photos on", phone::check, window, cx, |this, phone, found, window, cx| {
            if found.new == 0 {
                this.note = Some(format!("Nothing new: all {} photos and videos were imported before", found.total));
                return;
            }
            // Something else is being typed by now: leave that alone.
            if this.prompt.is_some() || this.properties.is_some() || this.player.is_some() {
                this.note = Some(format!("{} new photos and videos. Shift-I imports them", found.new));
                return;
            }
            this.note = None;
            let dest = phone::destination();
            let cursor = dest.len();
            this.open_prompt(PromptKind::PhoneImport { phone, found }, dest, cursor, window, cx);
        });
    }

    /// Read the phone in the background, then go on in the window.
    fn with_phone<T: Send + 'static>(
        &mut self,
        phone: Phone,
        doing: &str,
        read: fn(&Phone) -> Result<T, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Phone, T, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.phone_busy {
            return;
        }
        self.phone_busy = true;
        self.error = None;
        self.note = Some(format!("{doing} the {}…  Unlock it, and tap Trust if it asks", phone.name));
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let asked = phone.clone();
            let result = cx.background_executor().spawn(async move { read(&asked) }).await;
            this.update_in(cx, |this, window, cx| {
                this.phone_busy = false;
                match result {
                    Ok(value) => then(this, phone, value, window, cx),
                    Err(err) => {
                        this.note = None;
                        this.error = Some(err);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The import runs in its own process and shows on the Tasks page.
    fn start_phone_import(&mut self, phone: Phone, dest: PathBuf, cx: &mut Context<Self>) {
        self.open_tasks(true, cx);
        self.error = None;
        self.note = Some("Importing. This goes on when you close BeeFile; keep the phone connected".into());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { phone::import_apart(&phone, &dest) })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(message) => {
                        this.note = Some(message);
                        this.error = None;
                    }
                    Err(err) => {
                        this.note = None;
                        this.error = Some(err);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Tasks running now, here and in other BeeFile processes.
    fn running_tasks(&self) -> usize {
        tasks::running_count() + self.remote_tasks.iter().filter(|job| job.is_running()).count()
    }

    /// One task for the folders being measured. It ends when they are all
    /// measured, when the scans are stopped, or when asked to stop.
    fn sync_usage_task(&mut self) {
        if let Some((task, flag)) = &self.usage_task {
            if task.is_stopping() && Arc::ptr_eq(flag, &self.usage_cancel) {
                self.stop_usage_scans();
            }
        }
        if let Some((task, flag)) = &self.usage_task {
            let current = Arc::ptr_eq(flag, &self.usage_cancel);
            if !current || self.usage_pending.is_empty() {
                task.finish(if task.is_stopping() {
                    tasks::End::Cancelled
                } else if current {
                    tasks::End::Done("All folders measured".into())
                } else {
                    tasks::End::Cancelled
                });
                self.usage_task = None;
            }
        }
        if self.usage_pending.is_empty() {
            return;
        }
        let task = match &self.usage_task {
            Some((task, _)) => Arc::clone(task),
            None => {
                let shown = format::display_path(&self.cwd, &self.home);
                let task = tasks::start(format!("Measuring folder sizes in {shown}"));
                task.set_stop(Some(tasks::Stop::Flag(Arc::clone(&self.usage_cancel))));
                self.usage_task = Some((Arc::clone(&task), Arc::clone(&self.usage_cancel)));
                task
            }
        };
        let left = self.usage_pending.len();
        task.set_detail(format!("{left} {} left", if left == 1 { "folder" } else { "folders" }));
    }

    fn arm_watcher(&mut self) {
        if cloud::is_remote(&self.cwd) {
            // MEGA's change feed tells about changes there.
            self.watcher = None;
            return;
        }
        let tx = self.watch_tx.clone();
        let mut watcher =
            match notify::recommended_watcher(move |res: Result<notify::Event, notify::Error>| {
                if res.is_ok() {
                    let _ = tx.try_send(());
                }
            }) {
                Ok(watcher) => watcher,
                Err(_) => {
                    self.watcher = None;
                    return;
                }
            };
        if watcher
            .watch(&self.cwd, notify::RecursiveMode::NonRecursive)
            .is_err()
        {
            self.watcher = None;
            return;
        }
        self.watcher = Some(watcher);
    }

    fn spawn_theme_poll(&mut self, rx: async_channel::Receiver<()>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            if rx.recv().await.is_err() {
                break;
            }
            let executor = cx.background_executor().clone();
            executor
                .spawn(async { std::thread::sleep(Duration::from_millis(200)) })
                .await;
            while rx.try_recv().is_ok() {}
            let alive = this.update(cx, |this, cx| this.refresh_theme(cx, true));
            let Ok(retry) = alive else {
                break;
            };
            if !retry {
                continue;
            }
            let executor = cx.background_executor().clone();
            executor
                .spawn(async { std::thread::sleep(Duration::from_millis(200)) })
                .await;
            while rx.try_recv().is_ok() {}
            if this
                .update(cx, |this, cx| {
                    // The directory swap is over. Apply whatever is on disk now,
                    // including the Honey fallback when the palette is still gone.
                    this.omarchy_live = false;
                    this.refresh_theme(cx, true);
                })
                .is_err()
            {
                break;
            }
        })
        .detach();
    }

    fn arm_theme_watcher(&mut self) {
        self.theme_watcher = None;
        if self.theme_id != theme::ThemeId::Omarchy {
            return;
        }
        let dir = theme::omarchy_current_dir();
        if !dir.is_dir() {
            return;
        }
        let tx = self.theme_watch_tx.clone();
        let mut watcher =
            match notify::recommended_watcher(move |res: Result<notify::Event, notify::Error>| {
                if res.is_ok() {
                    let _ = tx.try_send(());
                }
            }) {
                Ok(watcher) => watcher,
                Err(_) => return,
            };
        if watcher
            .watch(&dir, notify::RecursiveMode::NonRecursive)
            .is_err()
        {
            return;
        }
        self.theme_watcher = Some(watcher);
    }

    /// Returns true when the Omarchy palette was missing and should be read again.
    fn refresh_theme(&mut self, cx: &mut Context<Self>, announce: bool) -> bool {
        let resolved = theme::resolve(self.theme_id);
        if self.theme_id == theme::ThemeId::Omarchy && !resolved.available && self.omarchy_live {
            return true;
        }
        let label_changed = self.theme_label != resolved.label;
        let changed = self.palette != resolved.palette || label_changed;
        self.omarchy_live = self.theme_id == theme::ThemeId::Omarchy && resolved.available;
        self.palette = resolved.palette;
        self.theme_label = resolved.label;
        if announce && label_changed {
            self.note = Some(format!("Theme: {}", self.theme_label));
        }
        if changed {
            cx.notify();
        }
        false
    }

    fn cycle_theme(&mut self, _: &CycleTheme, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.theme_id = self.theme_id.next();
        self.refresh_theme(cx, true);
        self.arm_theme_watcher();
        match theme::write_choice(&self.theme_file, self.theme_id) {
            Ok(()) => self.error = None,
            Err(err) => {
                self.error = Some(err);
                self.note = None;
            }
        }
        cx.notify();
    }

    fn reload(&mut self, cx: &mut Context<Self>, preserve: bool) {
        if cloud::is_remote(&self.cwd) {
            self.reload_mega(cx, preserve);
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        let cwd = self.cwd.clone();
        let select = self.pending_select.clone();
        let preserve = preserve && select.is_none();
        if !preserve {
            self.note = Some("Reading…".into());
        }
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let listed = executor.spawn(async move { fsops::list_dir(&cwd) }).await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match listed {
                    Ok(snap) => {
                        this.free = snap.free;
                        let mut entries = snap.entries;
                        this.apply_usage(&mut entries);
                        this.listing
                            .set_entries(entries, select.as_deref(), preserve);
                        this.scan_sizes(cx);
                        if select.is_some() {
                            this.pending_select = None;
                        }
                        this.follow_cursor();
                        if this.note.as_deref() == Some("Reading…") {
                            this.note = None;
                        }
                        this.error = None;
                    }
                    Err(err) => this.error = Some(err),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn navigate(
        &mut self,
        path: PathBuf,
        record: bool,
        select: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let remote = cloud::is_remote(&path);
        let path = if remote {
            if cloud::is_root(&path) {
                cloud::root()
            } else {
                path
            }
        } else {
            std::fs::canonicalize(&path).unwrap_or(path)
        };
        if remote {
            if !self.mega_ready(&path, cx) {
                return;
            }
            if self.mega.status() == cloud::Status::Ready
                && !cloud::is_root(&path)
                && self.mega.list(&path).is_none()
            {
                self.error = Some(format!("Not a folder on MEGA: {}", path.display()));
                cx.notify();
                return;
            }
        } else if !path.is_dir() {
            self.error = Some(format!("Not a directory: {}", path.display()));
            cx.notify();
            return;
        }
        if record && path != self.cwd {
            self.back.push(self.cwd.clone());
            if self.back.len() > 64 {
                self.back.remove(0);
            }
            self.forward.clear();
        }
        let changed = path != self.cwd;
        self.cwd = path;
        self.listing.set_cwd(&self.cwd);
        self.listing.query.clear();
        if changed {
            self.stop_usage_scans();
            self.marks.clear();
            self.listing.entries.clear();
            self.listing.rows.clear();
            self.listing.cursor = 0;
        }
        self.pending_select = select;
        self.prompt = None;
        self.help = false;
        self.tasks_on = false;
        self.menu = None;
        self.error = None;
        self.focus.focus(window);
        self.refresh_places();
        self.arm_watcher();
        self.set_title(window);
        self.reload(cx, !changed);
        cx.notify();
    }

    fn follow_cursor(&self) {
        if self.listing.len() > 0 {
            self.scroll
                .scroll_to_item(self.listing.cursor, ScrollStrategy::Center);
        }
    }

    fn reveal(&mut self, cx: &mut Context<Self>) {
        self.follow_cursor();
        cx.notify();
    }

    fn open_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(info) = self.listing.cursor_info() else {
            return;
        };
        let path = info.path.to_path_buf();
        let open_dir = info.is_parent || info.kind == Kind::Dir || path.is_dir();
        if open_dir {
            self.navigate(path, true, None, window, cx);
            return;
        }
        self.open_file(&path, cx);
    }

    fn open_file(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.promote_pane_player(path, cx) {
            return;
        }
        if crypt::is_encrypted_movie(path) && !self.openers.contains_key(crypt::EXT) {
            self.play_encrypted(path.to_path_buf(), true, None, cx);
            return;
        }
        if cloud::is_remote(path) {
            self.open_mega_file(path.to_path_buf(), cx);
            return;
        }
        let spec = openers::file_extension(path).and_then(|ext| self.openers.get(&ext).cloned());
        // Movies play in BeeFile, unless their extension is linked to an app.
        if spec.is_none() && player::is_video(path) {
            self.show_player(path, Media::File(path.to_path_buf()), true, cx);
            return;
        }
        let result = match &spec {
            Some(spec) => openers::launch_spec(spec, path),
            None => fsops::open_with_system(path),
        };
        self.menu = None;
        if let Err(err) = result {
            self.error = Some(err);
            self.note = None;
        }
        cx.notify();
    }

    fn action_owned(&self) -> Vec<PathBuf> {
        model::action_paths(&self.listing, &self.marks)
            .into_iter()
            .map(Path::to_path_buf)
            .collect()
    }

    fn require_paths(&mut self, cx: &mut Context<Self>) -> Option<Vec<PathBuf>> {
        let paths = self.action_owned();
        if paths.is_empty() {
            self.error = Some("Nothing selected".into());
            cx.notify();
            None
        } else {
            Some(paths)
        }
    }

    fn mark_cursor(&mut self) {
        if self.listing.cursor_is_parent() {
            return;
        }
        let Some(path) = self
            .listing
            .row_path(self.listing.cursor)
            .map(Path::to_path_buf)
        else {
            return;
        };
        self.marks.insert(path);
    }

    fn toggle_cursor_mark(&mut self) {
        if self.listing.cursor_is_parent() {
            return;
        }
        let Some(path) = self
            .listing
            .row_path(self.listing.cursor)
            .map(Path::to_path_buf)
        else {
            return;
        };
        if !self.marks.insert(path.clone()) {
            self.marks.remove(&path);
        }
    }

    fn open_prompt(
        &mut self,
        kind: PromptKind,
        text: String,
        cursor: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved_query = self.listing.query.clone();
        self.prompt = Some(PromptState {
            kind,
            text,
            cursor,
            saved_query,
        });
        self.help = false;
        self.menu = None;
        self.prompt_focus.focus(window);
        cx.notify();
    }

    fn close_prompt(&mut self, restore_query: bool, window: &mut Window) {
        let saved = self
            .prompt
            .as_ref()
            .map(|prompt| prompt.saved_query.clone());
        let was_filter = self
            .prompt
            .as_ref()
            .is_some_and(|prompt| matches!(prompt.kind, PromptKind::Filter));
        self.prompt = None;
        if restore_query && was_filter {
            if let Some(saved) = saved {
                self.listing.query = saved;
                self.listing.refilter();
            }
        }
        self.focus.focus(window);
    }

    fn sync_filter(&mut self) {
        let Some(text) = self.prompt.as_ref().and_then(|prompt| {
            matches!(prompt.kind, PromptKind::Filter).then(|| prompt.text.clone())
        }) else {
            return;
        };
        self.listing.query = text;
        self.listing.refilter();
    }

    fn spawn_work<F>(&mut self, cx: &mut Context<Self>, label: &str, clear_cut: bool, work: F)
    where
        F: FnOnce() -> Result<String, String> + Send + 'static,
    {
        self.start_work(cx, label, false, clear_cut, work);
    }

    /// The one copy, move, transfer or other file operation at a time.
    /// `cancellable`: Esc, or Stop on the Tasks page, stops it.
    fn start_work<F>(&mut self, cx: &mut Context<Self>, label: &str, cancellable: bool, clear_cut: bool, work: F)
    where
        F: FnOnce() -> Result<String, String> + Send + 'static,
    {
        if self.busy {
            self.error = Some(match self.busy_task.as_ref() {
                Some(task) => format!("Busy: {}  (Shift-T shows tasks)", task.title),
                None => "Busy".into(),
            });
            cx.notify();
            return;
        }
        fsops::reset_cancel();
        self.busy = true;
        self.can_cancel = cancellable;
        self.note = Some(if cancellable { format!("{label}   esc cancels") } else { label.into() });
        self.error = None;
        let task = tasks::start(label.trim_end_matches('…'));
        task.follow_transfer();
        if cancellable {
            task.set_stop(Some(tasks::Stop::Global));
        }
        self.busy_task = Some(Arc::clone(&task));
        cx.notify();
        self.watch_progress(cx);
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let result = executor.spawn(async move { work() }).await;
            task.finish_with(&result);
            this.update(cx, |this, cx| {
                this.busy = false;
                this.can_cancel = false;
                this.work_progress = None;
                this.busy_task = None;
                fsops::reset_cancel();
                match result {
                    Err(err) if err == fsops::CANCELLED => {
                        this.note = Some("Cancelled. What was done before stays.".into());
                        this.error = None;
                    }
                    Ok(message) => {
                        this.note = Some(message);
                        this.error = None;
                        if clear_cut {
                            this.clipboard = None;
                        }
                        let mega = Arc::clone(&this.mega);
                        let exists = |path: &PathBuf| {
                            if cloud::is_remote(path) {
                                mega.stat(path).is_some()
                            } else {
                                std::fs::symlink_metadata(path).is_ok()
                            }
                        };
                        this.marks.retain(|path| exists(path));
                        let clipboard_empty = this.clipboard.as_mut().is_some_and(|clip| {
                            let paths = match clip {
                                Clip::Copy(paths) | Clip::Cut(paths) => paths,
                            };
                            paths.retain(|path| exists(path));
                            paths.is_empty()
                        });
                        if clipboard_empty {
                            this.clipboard = None;
                        }
                        this.favorites = fsops::read_favorites(&this.favorites_file);
                    }
                    Err(err) => {
                        this.error = Some(err);
                        this.note = None;
                    }
                }
                // A copy, move, or delete changes folder sizes and drive fill.
                this.reset_usage();
                this.refresh_places();
                this.reload(cx, true);
            })
            .ok();
        })
        .detach();
    }

    /// `spawn_work` for copies, moves and transfers: Esc stops them.
    fn spawn_cancellable<F>(&mut self, cx: &mut Context<Self>, label: &str, clear_cut: bool, work: F)
    where
        F: FnOnce() -> Result<String, String> + Send + 'static,
    {
        self.start_work(cx, label, true, clear_cut, work);
    }

    fn confirm_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.prompt.clone() else {
            return;
        };
        match prompt.kind {
            PromptKind::PhoneImport { phone, .. } => match phone::parse_dest(&prompt.text) {
                Ok(dest) => {
                    self.close_prompt(false, window);
                    self.start_phone_import(phone, dest, cx);
                }
                Err(err) => {
                    self.error = Some(err);
                    cx.notify();
                }
            },
            PromptKind::Quit { .. } => {
                self.close_prompt(false, window);
                if self.busy {
                    self.quit_after_work(window, cx);
                } else {
                    self.quit_now(window, cx);
                }
            }
            PromptKind::MegaEmail => {
                let email = prompt.text.trim().to_string();
                self.close_prompt(false, window);
                if email.is_empty() {
                    cx.notify();
                    return;
                }
                self.open_prompt(PromptKind::MegaPassword { email }, String::new(), 0, window, cx);
            }
            PromptKind::PlayPassword { path, full } => {
                let password = prompt.text.clone();
                self.close_prompt(false, window);
                if password.is_empty() {
                    cx.notify();
                    return;
                }
                self.play_encrypted(path, full, Some(password), cx);
            }
            PromptKind::MegaPassword { email } => {
                let password = prompt.text.clone();
                self.close_prompt(false, window);
                if password.is_empty() {
                    cx.notify();
                    return;
                }
                self.mega_login = Some((email.clone(), password.clone()));
                self.mega.login(email, password, None);
                cx.notify();
            }
            PromptKind::MegaCode { email, password } => {
                let code = prompt.text.trim().to_string();
                self.close_prompt(false, window);
                if code.is_empty() {
                    cx.notify();
                    return;
                }
                self.mega.login(email, password, Some(code));
                cx.notify();
            }
            PromptKind::Filter => {
                self.close_prompt(false, window);
                cx.notify();
            }
            PromptKind::GoTo => {
                let path = fsops::expand_input(&prompt.text, &self.cwd, &self.home);
                let path = std::fs::canonicalize(&path).unwrap_or(path);
                self.close_prompt(false, window);
                if path.is_dir() {
                    self.navigate(path, true, None, window, cx);
                } else if path.is_file() {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned());
                    let parent = path
                        .parent()
                        .unwrap_or_else(|| Path::new("/"))
                        .to_path_buf();
                    self.navigate(parent, true, name, window, cx);
                } else {
                    self.error = Some(format!("No such path: {}", path.display()));
                    cx.notify();
                }
            }
            PromptKind::Rename { from } => {
                if let Err(err) = model::validate_name(&prompt.text) {
                    self.error = Some(err);
                    cx.notify();
                    return;
                }
                let parent = from
                    .parent()
                    .unwrap_or_else(|| Path::new("/"))
                    .to_path_buf();
                let dest = parent.join(&prompt.text);
                self.close_prompt(false, window);
                if dest == from {
                    cx.notify();
                    return;
                }
                self.marks.remove(&from);
                if cloud::is_remote(&from) {
                    let mega = Arc::clone(&self.mega);
                    let name = prompt.text.clone();
                    self.pending_select = Some(name.clone());
                    self.spawn_work(cx, "Renaming on MEGA…", false, move || {
                        mega.rename(&from, &name)?;
                        Ok(format!("Renamed to {name}"))
                    });
                    return;
                }
                let favorites_file = self.favorites_file.clone();
                self.spawn_work(cx, "Renaming…", false, move || {
                    fsops::rename(&from, &dest)?;
                    let _ = fsops::retarget_favorite(&favorites_file, &from, &dest);
                    Ok(format!("Renamed to {}", prompt.text))
                });
            }
            PromptKind::NewFile => {
                if let Err(err) = model::validate_name(&prompt.text) {
                    self.error = Some(err);
                    cx.notify();
                    return;
                }
                let path = self.cwd.join(&prompt.text);
                let name = prompt.text.clone();
                self.close_prompt(false, window);
                self.pending_select = Some(name.clone());
                if cloud::is_remote(&self.cwd) {
                    let mega = Arc::clone(&self.mega);
                    let dir = self.cwd.clone();
                    self.spawn_work(cx, "Creating on MEGA…", false, move || {
                        mega.create_file(&dir, &name)?;
                        Ok("Created file on MEGA".into())
                    });
                    return;
                }
                self.spawn_work(cx, "Creating…", false, move || {
                    fsops::create_file(&path)?;
                    Ok("Created file".into())
                });
            }
            PromptKind::NewDir => {
                if let Err(err) = model::validate_name(&prompt.text) {
                    self.error = Some(err);
                    cx.notify();
                    return;
                }
                let path = self.cwd.join(&prompt.text);
                let name = prompt.text.clone();
                self.close_prompt(false, window);
                self.pending_select = Some(name.clone());
                if cloud::is_remote(&self.cwd) {
                    let mega = Arc::clone(&self.mega);
                    let dir = self.cwd.clone();
                    self.spawn_work(cx, "Creating on MEGA…", false, move || {
                        mega.create_folder(&dir, &name)?;
                        Ok("Created folder on MEGA".into())
                    });
                    return;
                }
                self.spawn_work(cx, "Creating…", false, move || {
                    fsops::create_dir(&path)?;
                    Ok("Created folder".into())
                });
            }
            PromptKind::Trash { paths } => {
                let count = paths.len();
                self.close_prompt(false, window);
                for path in &paths {
                    self.marks.remove(path);
                }
                if paths.iter().any(|path| cloud::is_remote(path)) {
                    let mega = Arc::clone(&self.mega);
                    self.spawn_work(cx, "Moving to MEGA's Rubbish Bin…", false, move || {
                        mega.trash(&paths)
                    });
                    return;
                }
                self.spawn_work(cx, "Trashing…", false, move || {
                    for path in &paths {
                        fsops::trash(path)?;
                    }
                    Ok(format!("Trashed {count}"))
                });
            }
            PromptKind::Delete { paths } => {
                let count = paths.len();
                self.close_prompt(false, window);
                for path in &paths {
                    self.marks.remove(path);
                }
                if paths.iter().any(|path| cloud::is_remote(path)) {
                    let mega = Arc::clone(&self.mega);
                    self.spawn_work(cx, "Deleting from MEGA…", false, move || mega.delete(&paths));
                    return;
                }
                self.spawn_work(cx, "Deleting…", false, move || {
                    for path in &paths {
                        fsops::delete_permanent(path)?;
                    }
                    Ok(format!("Deleted {count}"))
                });
            }
            PromptKind::EncryptAsk { transfer, .. } => {
                self.close_prompt(false, window);
                match self.saved_password.clone() {
                    Some(password) => self.encrypt_transfer(transfer, password, false, cx),
                    None => self.open_prompt(
                        PromptKind::EncryptPassword(transfer),
                        String::new(),
                        0,
                        window,
                        cx,
                    ),
                }
            }
            PromptKind::EncryptRemember { transfer, password } => {
                self.close_prompt(false, window);
                self.encrypt_transfer(transfer, password, true, cx);
            }
            PromptKind::EncryptPassword(transfer) => {
                if prompt.text.chars().count() < crypt::MIN_PASSWORD {
                    self.error = Some(format!(
                        "The password needs at least {} characters",
                        crypt::MIN_PASSWORD
                    ));
                    cx.notify();
                    return;
                }
                self.error = None;
                self.close_prompt(false, window);
                let kind = PromptKind::EncryptRepeat { transfer, password: prompt.text };
                self.open_prompt(kind, String::new(), 0, window, cx);
            }
            PromptKind::EncryptRepeat { transfer, password } => {
                self.close_prompt(false, window);
                if prompt.text != password {
                    self.error = Some("The passwords differ. Type it again.".into());
                    self.open_prompt(PromptKind::EncryptPassword(transfer), String::new(), 0, window, cx);
                    return;
                }
                self.error = None;
                if self.saved_password.as_deref() == Some(password.as_str()) {
                    self.encrypt_transfer(transfer, password, false, cx);
                } else {
                    let kind = PromptKind::EncryptRemember { transfer, password };
                    self.open_prompt(kind, String::new(), 0, window, cx);
                }
            }
            PromptKind::NamesPassword { paths, turn_on } => {
                if prompt.text.chars().count() < crypt::MIN_PASSWORD {
                    self.error = Some(format!(
                        "The password needs at least {} characters",
                        crypt::MIN_PASSWORD
                    ));
                    cx.notify();
                    return;
                }
                self.error = None;
                self.close_prompt(false, window);
                let kind = PromptKind::NamesRepeat { paths, turn_on, password: prompt.text };
                self.open_prompt(kind, String::new(), 0, window, cx);
            }
            PromptKind::NamesRepeat { paths, turn_on, password } => {
                self.close_prompt(false, window);
                if prompt.text != password {
                    self.error = Some("The passwords differ. Type it again.".into());
                    let kind = PromptKind::NamesPassword { paths, turn_on };
                    self.open_prompt(kind, String::new(), 0, window, cx);
                    return;
                }
                self.error = None;
                self.saved_password = Some(password.clone());
                let mega = Arc::clone(&self.mega);
                let label = if paths.is_empty() { "Saving the password…" } else { "Scrambling names…" };
                if turn_on {
                    self.scramble_names = true;
                }
                self.spawn_cancellable(cx, label, false, move || {
                    crypt::save_password(&password)
                        .map_err(|err| format!("The password was not saved: {err}"))?;
                    mega.refresh_names();
                    let mut message = "Password saved in the keyring".to_string();
                    if turn_on {
                        names::set_scramble(true)
                            .map_err(|err| format!("Could not turn scrambling on: {err}"))?;
                        message.push_str(". New names on MEGA are scrambled");
                    }
                    if !paths.is_empty() {
                        message = format!("{message}. {}", mega.set_scrambled(&paths, true)?);
                    }
                    Ok(message)
                });
            }
            PromptKind::LinkOpen { path, ext } => {
                let spec = prompt.text.trim().to_string();
                self.close_prompt(false, window);
                if spec.is_empty() {
                    self.unlink_extension(&ext, cx);
                    return;
                }
                self.use_opener(ext, spec.clone(), spec, path, false, cx);
            }
        }
    }

    fn handle_prompt_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.prompt.as_ref() else {
            return;
        };
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let confirm_kind = prompt.kind.is_confirm();
        self.ate_key = true;

        if !mods.control && !mods.alt {
            match (prompt.kind.clone(), key) {
                (PromptKind::EncryptAsk { transfer, .. }, "n") => {
                    self.close_prompt(false, window);
                    self.plain_transfer(transfer, window, cx);
                    return;
                }
                (PromptKind::EncryptAsk { transfer, .. }, "o") => {
                    self.close_prompt(false, window);
                    self.open_prompt(PromptKind::EncryptPassword(transfer), String::new(), 0, window, cx);
                    return;
                }
                (PromptKind::EncryptAsk { transfer, saved: true }, "f") => {
                    self.saved_password = None;
                    cx.background_executor()
                        .spawn(async { crypt::forget_password() })
                        .detach();
                    self.note = Some("Forgot the saved password".into());
                    self.close_prompt(false, window);
                    self.open_prompt(PromptKind::EncryptPassword(transfer), String::new(), 0, window, cx);
                    return;
                }
                (PromptKind::EncryptRemember { transfer, password }, "n") => {
                    self.close_prompt(false, window);
                    self.encrypt_transfer(transfer, password, false, cx);
                    return;
                }
                _ => {}
            }
        }
        if key == "escape" || (confirm_kind && key == "n" && !mods.control && !mods.alt) {
            self.close_prompt(true, window);
            self.error = None;
            cx.notify();
            return;
        }
        if key == "enter" || (confirm_kind && key == "y" && !mods.control && !mods.alt) {
            self.confirm_prompt(window, cx);
            return;
        }
        if confirm_kind {
            return;
        }
        if mods.control && !mods.alt {
            match key {
                "a" => {
                    if let Some(prompt) = self.prompt.as_mut() {
                        prompt.cursor = 0;
                    }
                }
                "e" => {
                    if let Some(prompt) = self.prompt.as_mut() {
                        let len = prompt.text.len();
                        prompt.cursor = len;
                    }
                }
                "u" => {
                    if let Some(prompt) = self.prompt.as_mut() {
                        prompt.clear();
                    }
                }
                "w" => {
                    if let Some(prompt) = self.prompt.as_mut() {
                        prompt.kill_word();
                    }
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        let flat = text.replace(['\n', '\r'], " ");
                        if let Some(prompt) = self.prompt.as_mut() {
                            prompt.insert(&flat);
                        }
                    }
                }
                _ => return,
            }
            self.sync_filter();
            self.reveal(cx);
            return;
        }
        if mods.control || mods.alt || mods.platform || mods.function {
            return;
        }
        match key {
            "backspace" => {
                if let Some(prompt) = self.prompt.as_mut() {
                    prompt.backspace();
                }
            }
            "delete" => {
                if let Some(prompt) = self.prompt.as_mut() {
                    prompt.delete_forward();
                }
            }
            "left" => {
                if let Some(prompt) = self.prompt.as_mut() {
                    prompt.move_left();
                }
            }
            "right" => {
                if let Some(prompt) = self.prompt.as_mut() {
                    prompt.move_right();
                }
            }
            "home" => {
                if let Some(prompt) = self.prompt.as_mut() {
                    prompt.cursor = 0;
                }
            }
            "end" => {
                if let Some(prompt) = self.prompt.as_mut() {
                    let len = prompt.text.len();
                    prompt.cursor = len;
                }
            }
            _ => {
                let typed = event
                    .keystroke
                    .key_char
                    .clone()
                    .filter(|text| !text.is_empty() && !text.chars().any(|c| c.is_control()));
                if let Some(typed) = typed {
                    if let Some(prompt) = self.prompt.as_mut() {
                        prompt.insert(&typed);
                    }
                } else {
                    return;
                }
            }
        }
        self.sync_filter();
        self.reveal(cx);
    }

    fn quit(&mut self, _: &Quit, window: &mut Window, cx: &mut Context<Self>) {
        if self.may_close(window, cx) {
            self.quit_now(window, cx);
        }
    }

    /// True when nothing would be cut off by closing. Otherwise asks whether
    /// to stop the running work and quit, and answers false.
    fn may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.busy {
            return true;
        }
        if !self.quitting {
            let what = self
                .busy_task
                .as_ref()
                .map(|task| task.title.clone())
                .unwrap_or_else(|| "A file operation".into());
            let can_stop = self.can_cancel;
            self.open_prompt(PromptKind::Quit { what, can_stop }, String::new(), 0, window, cx);
        }
        false
    }

    /// Quit was confirmed: stop what can be stopped, wait for the file
    /// operation to end (it cleans up its part file), then quit. Work that
    /// cannot be stopped, such as a delete, gets a minute to finish.
    fn quit_after_work(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.quitting = true;
        for task in tasks::list() {
            if task.can_stop() {
                task.stop();
            }
        }
        self.can_cancel = false;
        self.note = Some("Stopping the running work, then closing…".into());
        self.error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let started = Instant::now();
            loop {
                cx.background_executor().timer(Duration::from_millis(150)).await;
                let done = this
                    .update(cx, |this, _| !this.busy || started.elapsed() > Duration::from_secs(60))
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
            this.update_in(cx, |this, window, cx| this.quit_now(window, cx)).ok();
        })
        .detach();
    }

    fn quit_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Stop the players first, so a movie's place is saved.
        let players: Vec<Entity<PlayerView>> = self
            .player
            .take()
            .into_iter()
            .chain(self.pane_player.take().map(|(_, view)| view))
            .chain(std::mem::take(&mut self.retired_players))
            .collect();
        for view in players {
            view.update(cx, |view, _| view.release(window));
        }
        if let Some((view, _)) = self.slideshow.take() {
            view.update(cx, |view, _| view.release(window));
        }
        player::wait_closed(Duration::from_secs(2));
        cx.quit();
    }

    fn open(&mut self, _: &Open, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.open_cursor(window, cx);
    }

    fn go_parent(&mut self, _: &GoParent, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let Some(parent) = self.cwd.parent() else {
            return;
        };
        let name = self
            .cwd
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        self.navigate(parent.to_path_buf(), true, name, window, cx);
    }

    fn go_home(&mut self, _: &GoHome, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.navigate(self.home.clone(), true, None, window, cx);
    }

    fn go_back(&mut self, _: &GoBack, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let Some(prev) = self.back.pop() else {
            return;
        };
        self.forward.push(self.cwd.clone());
        self.navigate(prev, false, None, window, cx);
    }

    fn go_forward(&mut self, _: &GoForward, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let Some(next) = self.forward.pop() else {
            return;
        };
        self.back.push(self.cwd.clone());
        self.navigate(next, false, None, window, cx);
    }

    fn move_down(&mut self, _: &MoveDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        if self.help || self.tasks_on {
            self.scroll_help(px(ROW_H), cx);
            return;
        }
        self.listing.move_by(1);
        self.reveal(cx);
    }

    fn move_up(&mut self, _: &MoveUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        if self.help || self.tasks_on {
            self.scroll_help(px(-ROW_H), cx);
            return;
        }
        self.listing.move_by(-1);
        self.reveal(cx);
    }

    fn move_top(&mut self, _: &MoveTop, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        if self.help || self.tasks_on {
            self.scroll_help(px(-1e6), cx);
            return;
        }
        self.listing.move_to(0);
        self.reveal(cx);
    }

    fn move_bottom(&mut self, _: &MoveBottom, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        if self.help || self.tasks_on {
            self.scroll_help(px(1e6), cx);
            return;
        }
        self.listing.move_to(usize::MAX);
        self.reveal(cx);
    }

    fn page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        if self.help || self.tasks_on {
            self.scroll_help(px(ROW_H * 10.), cx);
            return;
        }
        self.listing.move_by(16);
        self.reveal(cx);
    }

    fn page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        if self.help || self.tasks_on {
            self.scroll_help(px(-ROW_H * 10.), cx);
            return;
        }
        self.listing.move_by(-16);
        self.reveal(cx);
    }

    /// Scroll the help page by `delta`. Positive moves down.
    fn scroll_help(&mut self, delta: Pixels, cx: &mut Context<Self>) {
        let max = self.help_scroll.max_offset().height;
        let mut offset = self.help_scroll.offset();
        offset.y = (offset.y - delta).clamp(-max, px(0.));
        self.help_scroll.set_offset(offset);
        cx.notify();
    }

    fn toggle_hidden(&mut self, _: &ToggleHidden, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.flip_hidden(cx);
    }

    fn flip_hidden(&mut self, cx: &mut Context<Self>) {
        self.listing.show_hidden = !self.listing.show_hidden;
        self.listing.refilter();
        self.menu = None;
        self.reveal(cx);
    }

    fn cycle_sort(&mut self, _: &CycleSort, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.listing.cycle_sort();
        self.reveal(cx);
    }

    fn toggle_sort_dir(&mut self, _: &ToggleSortDir, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.listing.toggle_direction();
        self.reveal(cx);
    }

    fn refresh(&mut self, _: &Refresh, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        if cloud::is_remote(&self.cwd) {
            self.reread_mega(cx);
        }
        self.refresh_places();
        self.reset_usage();
        self.reload(cx, true);
    }

    /// Read the MEGA file list again, and say so, or why not.
    fn reread_mega(&mut self, cx: &mut Context<Self>) {
        match self.mega.reload() {
            cloud::Reload::Started => {
                self.note = Some("Reading the MEGA file list again…".into());
                self.error = None;
            }
            cloud::Reload::TooSoon(left) => {
                self.note = Some(format!(
                    "The MEGA file list was read moments ago. Again in {} s; MEGA blocks accounts that ask too often.",
                    left.as_secs().max(1)
                ));
            }
            cloud::Reload::NotConnected => {
                self.error = Some("MEGA is not connected".into());
            }
        }
        cx.notify();
    }

    fn yank(&mut self, _: &Yank, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let Some(paths) = self.require_paths(cx) else {
            return;
        };
        let count = paths.len();
        self.clipboard = Some(Clip::Copy(paths));
        self.note = Some(format!("Copied {count}"));
        self.error = None;
        cx.notify();
    }

    fn cut(&mut self, _: &Cut, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let Some(paths) = self.require_paths(cx) else {
            return;
        };
        let count = paths.len();
        self.clipboard = Some(Clip::Cut(paths));
        self.note = Some(format!("Cut {count}"));
        self.error = None;
        cx.notify();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        self.paste_clip(false, window, cx);
    }

    fn paste_encrypted(&mut self, _: &PasteEncrypted, window: &mut Window, cx: &mut Context<Self>) {
        self.paste_clip(true, window, cx);
    }

    fn paste_clip(&mut self, ask_encrypt: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let Some(clip) = self.clipboard.clone() else {
            self.error = Some("Clipboard is empty".into());
            cx.notify();
            return;
        };
        let dest = self.cwd.clone();
        let cut = matches!(clip, Clip::Cut(_));
        let sources = match clip {
            Clip::Copy(paths) | Clip::Cut(paths) => paths,
        };
        if ask_encrypt {
            let transfer = Transfer { paths: sources, dest, copy: !cut, paste: true, only_movies: false };
            let saved = self.saved_password.is_some();
            self.open_prompt(PromptKind::EncryptAsk { transfer, saved }, String::new(), 0, window, cx);
            return;
        }
        if !std::mem::take(&mut self.force_plain) && movies_for_mega(&sources, &dest) {
            let transfer = Transfer { paths: sources, dest, copy: !cut, paste: true, only_movies: true };
            self.encrypt_by_default(transfer, cx);
            return;
        }
        if cloud::is_remote(&dest) || sources.iter().any(|path| cloud::is_remote(path)) {
            self.transfer_mega(sources, dest, !cut, cut, cx);
            return;
        }
        self.spawn_cancellable(cx, "Pasting…", cut, move || {
            let count = sources.len();
            for src in &sources {
                if cut {
                    fsops::move_into(src, &dest)?;
                } else {
                    fsops::copy_into(src, &dest)?;
                }
            }
            Ok(format!("Pasted {count}"))
        });
    }

    fn drag_paths_for(&self, path: &Path) -> Vec<PathBuf> {
        if !self.marks.contains(path) {
            return vec![path.to_path_buf()];
        }
        let mut paths: Vec<PathBuf> = self
            .listing
            .entries
            .iter()
            .filter(|entry| self.marks.contains(&entry.path))
            .map(|entry| entry.path.clone())
            .collect();
        if !paths.iter().any(|item| item == path) {
            paths.push(path.to_path_buf());
        }
        paths
    }

    fn accept_drop(
        &mut self,
        paths: Vec<PathBuf>,
        dest: PathBuf,
        copy: bool,
        cx: &mut Context<Self>,
    ) {
        if !std::mem::take(&mut self.force_plain) && movies_for_mega(&paths, &dest) {
            let transfer = Transfer { paths, dest, copy, paste: false, only_movies: true };
            self.encrypt_by_default(transfer, cx);
            return;
        }
        if cloud::is_remote(&dest) || paths.iter().any(|path| cloud::is_remote(path)) {
            if !copy && paths.iter().all(|path| path.parent() == Some(dest.as_path())) {
                return;
            }
            self.transfer_mega(paths, dest, copy, false, cx);
            return;
        }
        if !copy
            && paths
                .iter()
                .all(|path| path.parent() == Some(dest.as_path()))
        {
            return;
        }
        self.spawn_cancellable(
            cx,
            if copy { "Copying…" } else { "Moving…" },
            false,
            move || fsops::drop_into(&paths, &dest, copy),
        );
    }

    /// A drop with Alt held: ask whether to encrypt the copies.
    fn ask_encrypt(
        &mut self,
        paths: Vec<PathBuf>,
        dest: PathBuf,
        copy: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let transfer = Transfer { paths, dest, copy, paste: false, only_movies: false };
        let saved = self.saved_password.is_some();
        self.open_prompt(PromptKind::EncryptAsk { transfer, saved }, String::new(), 0, window, cx);
    }

    /// Read the saved encryption password off the UI thread: the keyring
    /// may be slow, or ask to be unlocked.
    fn load_saved_password(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn(async { crypt::saved_password() })
                .await;
            this.update(cx, |this, _| this.saved_password = saved).ok();
        })
        .detach();
    }

    /// The transfer the status bar shows: MEGA's, else local work's.
    fn active_progress(&self) -> Option<Arc<cloud::Progress>> {
        self.mega.progress().or_else(|| self.work_progress.clone())
    }

    /// The question answered no: copy or move as without Alt.
    fn plain_transfer(&mut self, transfer: Transfer, window: &mut Window, cx: &mut Context<Self>) {
        // Plain was asked for: movies bound for MEGA stay plain too.
        self.force_plain = true;
        if transfer.paste {
            self.paste_clip(false, window, cx);
        } else {
            self.accept_drop(transfer.paths, transfer.dest, transfer.copy, cx);
        }
    }

    /// Movies copied or moved to MEGA are encrypted without being asked:
    /// with the saved password, or one asked for now when none is saved.
    fn encrypt_by_default(&mut self, transfer: Transfer, cx: &mut Context<Self>) {
        match self.saved_password.clone() {
            Some(password) => self.encrypt_transfer(transfer, password, false, cx),
            None => {
                self.note = Some(
                    "Movies go to MEGA encrypted. Choose a password. Esc cancels; Alt-p, then n, copies them plain."
                        .into(),
                );
                self.error = None;
                self.pending_encrypt = Some(transfer);
                cx.notify();
            }
        }
    }

    /// Copy or move `transfer` as `.age` files sealed with `password`. A move
    /// reads each encrypted file back before it deletes the originals. Into
    /// MEGA, the files are encrypted in a local staging folder first.
    /// `remember`: save the password in the keyring first.
    fn encrypt_transfer(
        &mut self,
        transfer: Transfer,
        password: String,
        remember: bool,
        cx: &mut Context<Self>,
    ) {
        let Transfer { paths, dest, copy, paste, only_movies } = transfer;
        let seal = if only_movies { crypt::encrypt_movies_into } else { crypt::encrypt_into };
        if paths.iter().any(|path| cloud::is_remote(path)) {
            self.error = Some("Encryption works on local files: download them from MEGA first".into());
            cx.notify();
            return;
        }
        if self.busy {
            self.error = Some("Busy".into());
            cx.notify();
            return;
        }
        if remember {
            self.saved_password = Some(password.clone());
        }
        let progress = cloud::Progress::new("Encrypting", 0, 0);
        self.work_progress = Some(Arc::clone(&progress));
        // Saving runs first, with the work, off the UI thread. A failure is
        // reported after the result, not fatal.
        let names_mega = Arc::clone(&self.mega);
        let save = move |password: &str| -> String {
            if !remember {
                return String::new();
            }
            match crypt::save_password(password) {
                Ok(()) => {
                    names_mega.refresh_names();
                    ". Password saved in the keyring".into()
                }
                Err(err) => format!(". The password was not saved: {err}"),
            }
        };
        let clear_cut = paste && !copy;
        if !copy {
            for path in &paths {
                self.marks.remove(path);
            }
        }
        let summary = move |outcome: &crypt::Outcome| {
            let sealed = outcome.files - outcome.plain;
            let mut message = format!(
                "{} {} {}",
                if copy { "Encrypted" } else { "Encrypted and moved" },
                sealed,
                match (only_movies, sealed == 1) {
                    (true, true) => "movie",
                    (true, false) => "movies",
                    (false, true) => "file",
                    (false, false) => "files",
                }
            );
            if outcome.plain > 0 {
                message.push_str(&format!(", {} other {} as they are", outcome.plain, if outcome.plain == 1 { "file" } else { "files" }));
            }
            if outcome.skipped > 0 {
                message.push_str(&format!(", {} links or special files left out", outcome.skipped));
            }
            message
        };
        let remove_originals = move |paths: &[PathBuf]| -> Result<(), String> {
            for path in paths {
                fsops::delete_permanent(path)?;
            }
            Ok(())
        };
        if !cloud::is_remote(&dest) {
            self.spawn_cancellable(cx, "Encrypting…", clear_cut, move || {
                let saved = save(&password);
                let outcome = seal(&paths, &dest, &password, !copy, &progress)?;
                if !copy {
                    remove_originals(&paths)?;
                }
                Ok(format!("{}{saved}", summary(&outcome)))
            });
            return;
        }
        let mega = Arc::clone(&self.mega);
        self.spawn_cancellable(cx, "Encrypting for MEGA…", clear_cut, move || {
            let staging = cloud::cache_dir().join(format!(".encrypt-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&staging);
            std::fs::create_dir_all(&staging)
                .map_err(|err| format!("{}: {err}", staging.display()))?;
            let result = (|| {
                let saved = save(&password);
                let outcome = seal(&paths, &staging, &password, !copy, &progress)?;
                // MEGA leaves taken names alone; a move must not then delete.
                for made in &outcome.made {
                    if let Some(name) = made.file_name() {
                        if mega.stat(&dest.join(name)).is_some() {
                            return Err(format!(
                                "{} is already on MEGA. Nothing was {}.",
                                name.to_string_lossy(),
                                if copy { "copied" } else { "moved" }
                            ));
                        }
                    }
                }
                mega.upload_into(&outcome.made, &dest)?;
                if !copy {
                    remove_originals(&paths)?;
                }
                Ok(format!("{} to MEGA{saved}", summary(&outcome)))
            })();
            let _ = std::fs::remove_dir_all(&staging);
            result
        });
    }

    /// Hand a file drag to the compositor once it reaches the window edge, so it
    /// can be dropped into another app. Inside the window the drag stays BeeFile's.
    fn maybe_drag_out(
        &mut self,
        event: &DragMoveEvent<FileDrag>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pos = event.event.position;
        let bounds = event.bounds;
        let edge = px(4.);
        let near_edge = pos.x <= bounds.left() + edge
            || pos.y <= bounds.top() + edge
            || pos.x >= bounds.right() - edge
            || pos.y >= bounds.bottom() - edge;
        if !near_edge {
            return;
        }
        let mut paths = event.drag(cx).paths.clone();
        if paths.iter().any(|path| cloud::is_remote(path)) {
            // Other apps need real files: hand over the downloaded copies,
            // or fetch them now so the next drag can.
            match self.mega_drag_files(&paths, cx) {
                Some(local) => paths = local,
                None => {
                    cx.stop_active_drag(window);
                    return;
                }
            }
        }
        if cx.start_file_drag(&paths) {
            cx.stop_active_drag(window);
            self.outgoing_drag = Some(paths);
        }
    }

    fn copy_path(&mut self, _: &CopyPath, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let Some(info) = self.listing.cursor_info() else {
            return;
        };
        let path = info.path.to_path_buf();
        self.copy_path_of(&path, cx);
    }

    fn copy_path_of(&mut self, path: &Path, cx: &mut Context<Self>) {
        let text = path.display().to_string();
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        self.menu = None;
        self.note = Some("Path copied".into());
        self.error = None;
        cx.notify();
    }

    fn trash_action(&mut self, _: &TrashAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let Some(paths) = self.require_paths(cx) else {
            return;
        };
        self.open_prompt(PromptKind::Trash { paths }, String::new(), 0, window, cx);
    }

    fn delete_permanent(
        &mut self,
        _: &DeletePermanent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.typing() {
            return;
        }
        let Some(paths) = self.require_paths(cx) else {
            return;
        };
        self.open_prompt(PromptKind::Delete { paths }, String::new(), 0, window, cx);
    }

    fn rename_action(&mut self, _: &RenameAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        if self.listing.cursor_is_parent() {
            self.error = Some("Cannot rename ..".into());
            cx.notify();
            return;
        }
        let Some(info) = self.listing.cursor_info() else {
            return;
        };
        let name = info.name.to_string();
        let from = info.path.to_path_buf();
        let cursor = model::extension_cursor(&name);
        self.open_prompt(PromptKind::Rename { from }, name, cursor, window, cx);
    }

    fn new_file(&mut self, _: &NewFile, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.open_prompt(PromptKind::NewFile, String::new(), 0, window, cx);
    }

    fn new_dir(&mut self, _: &NewDir, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.open_prompt(PromptKind::NewDir, String::new(), 0, window, cx);
    }

    fn go_to(&mut self, _: &GoTo, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let text = self.cwd.display().to_string();
        let cursor = text.len();
        self.open_prompt(PromptKind::GoTo, text, cursor, window, cx);
    }

    fn filter(&mut self, _: &Filter, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompt.is_some() {
            return;
        }
        let text = self.listing.query.clone();
        let cursor = text.len();
        self.open_prompt(PromptKind::Filter, text, cursor, window, cx);
    }

    fn toggle_help(&mut self, _: &ToggleHelp, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.menu = None;
        self.help = !self.help;
        self.tasks_on = false;
        self.help_scroll.set_offset(Point::default());
        cx.notify();
    }

    fn toggle_tasks(&mut self, _: &ToggleTasks, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.open_tasks(!self.tasks_on, cx);
    }

    fn open_tasks(&mut self, open: bool, cx: &mut Context<Self>) {
        self.menu = None;
        self.tasks_on = open;
        self.help = false;
        self.help_scroll.set_offset(Point::default());
        self.sync_usage_task();
        cx.notify();
    }

    fn toggle_mark(&mut self, _: &ToggleMark, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.toggle_cursor_mark();
        self.listing.move_by(1);
        self.reveal(cx);
    }

    fn mark_down(&mut self, _: &MarkDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.mark_cursor();
        self.listing.move_by(1);
        self.mark_cursor();
        self.reveal(cx);
    }

    fn mark_up(&mut self, _: &MarkUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.mark_cursor();
        self.listing.move_by(-1);
        self.mark_cursor();
        self.reveal(cx);
    }

    fn mark_all(&mut self, _: &MarkAll, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let paths: Vec<PathBuf> = self
            .listing
            .rows
            .iter()
            .filter_map(|row| match row {
                model::Row::Item(index) => self
                    .listing
                    .entries
                    .get(*index)
                    .map(|entry| entry.path.clone()),
                model::Row::Parent => None,
            })
            .collect();
        let all_marked = paths.iter().all(|path| self.marks.contains(path));
        if all_marked {
            for path in paths {
                self.marks.remove(&path);
            }
        } else {
            self.marks.extend(paths);
        }
        cx.notify();
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.ate_key {
            return;
        }
        if self.menu.take().is_some() {
            cx.notify();
            return;
        }
        if self.properties.is_some() {
            self.close_properties(window, cx);
            return;
        }
        if self.prompt.is_some() {
            self.close_prompt(true, window);
            cx.notify();
            return;
        }
        if self.tasks_on {
            self.tasks_on = false;
            cx.notify();
            return;
        }
        if self.busy && self.can_cancel {
            fsops::request_cancel();
            self.can_cancel = false;
            self.note = Some("Cancelling…".into());
            self.error = None;
            cx.notify();
            return;
        }
        if !self.listing.query.is_empty() {
            self.listing.query.clear();
            self.listing.refilter();
            cx.notify();
            return;
        }
        if self.help {
            self.help = false;
            cx.notify();
            return;
        }
        if self.error.take().is_some() || self.note.take().is_some() {
            cx.notify();
        }
    }

    fn on_row_click(
        &mut self,
        ix: usize,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.prompt.is_some() {
            self.close_prompt(false, window);
        }
        let now = Instant::now();
        let double = self.last_click.is_some_and(|(prev, at)| {
            prev == ix && now.duration_since(at) < Duration::from_millis(350)
        });
        self.last_click = Some((ix, now));
        if event.modifiers.shift {
            let start = self.listing.cursor.min(ix);
            let end = self.listing.cursor.max(ix);
            for row in start..=end {
                self.listing.cursor = row;
                self.mark_cursor();
            }
        }
        self.listing.move_to(ix);
        self.focus.focus(window);
        if double && !event.modifiers.shift {
            self.open_cursor(window, cx);
        } else {
            self.reveal(cx);
        }
    }

    fn open_menu(
        &mut self,
        path: PathBuf,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.prompt.is_some() || self.help || self.tasks_on || self.properties.is_some() {
            return;
        }
        if cloud::is_remote(&path) {
            self.menu = Some(ContextMenu {
                listed: path.clone(),
                path,
                position,
                ext: None,
                apps: Vec::new(),
                text: false,
            });
            self.focus.focus(window);
            cx.notify();
            return;
        }
        let listed = path.clone();
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let is_file = path.is_file();
        let is_dir = path.is_dir();
        let favorite = self.favorites.iter().any(|have| have == &path);
        if !is_file && !is_dir && !favorite {
            self.menu = None;
            cx.notify();
            return;
        }
        let ext = if is_file {
            openers::file_extension(&path)
        } else {
            None
        };
        let mut apps = ext
            .as_ref()
            .map(|ext| openers::apps_for_extension(ext))
            .unwrap_or_default();
        if let Some(ext) = &ext {
            if let Some(spec) = self.openers.get(ext) {
                if let Some(index) = apps.iter().position(|app| &app.id == spec) {
                    let app = apps.remove(index);
                    apps.insert(0, app);
                }
            }
        }
        apps.truncate(12);
        let text = is_file && openers::is_text_file(&path);
        self.menu = Some(ContextMenu {
            path,
            listed,
            position,
            ext,
            apps,
            text,
        });
        self.focus.focus(window);
        cx.notify();
    }

    fn use_opener(
        &mut self,
        ext: String,
        spec: String,
        display: String,
        path: PathBuf,
        already: bool,
        cx: &mut Context<Self>,
    ) {
        match openers::set_opener(&self.openers_file, &ext, &spec) {
            Ok(()) => {
                self.openers = openers::read_openers(&self.openers_file);
                match openers::launch_spec(&spec, &path) {
                    Ok(()) => {
                        self.error = None;
                        self.note = Some(if already {
                            format!("Opened with {display}")
                        } else {
                            format!("Linked .{ext} to {display}")
                        });
                    }
                    Err(err) => {
                        self.error = Some(err);
                        self.note = None;
                    }
                }
            }
            Err(err) => {
                self.error = Some(err);
                self.note = None;
            }
        }
        self.menu = None;
        cx.notify();
    }

    fn unlink_extension(&mut self, ext: &str, cx: &mut Context<Self>) {
        match openers::clear_opener(&self.openers_file, ext) {
            Ok(()) => {
                self.openers = openers::read_openers(&self.openers_file);
                self.error = None;
                self.note = Some(format!("Cleared .{ext}"));
            }
            Err(err) => {
                self.error = Some(err);
                self.note = None;
            }
        }
        self.menu = None;
        cx.notify();
    }

    fn prompt_opener(
        &mut self,
        path: PathBuf,
        ext: String,
        prefill: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cursor = prefill.len();
        self.open_prompt(
            PromptKind::LinkOpen { path, ext },
            prefill,
            cursor,
            window,
            cx,
        );
    }

    fn toggle_favorite(&mut self, path: &Path, cx: &mut Context<Self>) {
        match fsops::toggle_favorite(&self.favorites_file, path) {
            Ok(added) => {
                self.favorites = fsops::read_favorites(&self.favorites_file);
                self.error = None;
                let name = folder_label(path, &self.home);
                self.note = Some(if added {
                    format!("Added {name}")
                } else {
                    format!("Removed {name}")
                });
            }
            Err(err) => {
                self.error = Some(err);
                self.note = None;
            }
        }
        self.menu = None;
        cx.notify();
    }

    fn open_here(&mut self, app: fsops::HereApp, path: &Path, cx: &mut Context<Self>) {
        match fsops::open_here(app, path) {
            Ok(()) => {
                self.error = None;
                let name = folder_label(path, &self.home);
                self.note = Some(format!("{} in {name}", app.label()));
            }
            Err(err) => {
                self.error = Some(err);
                self.note = None;
            }
        }
        self.menu = None;
        cx.notify();
    }

    fn open_with_beenote(&mut self, path: &Path, cx: &mut Context<Self>) {
        match fsops::open_beenote(path) {
            Ok(()) => {
                self.error = None;
                self.note = Some("Opened with BeeNote".into());
            }
            Err(err) => {
                self.error = Some(err);
                self.note = None;
            }
        }
        self.menu = None;
        cx.notify();
    }

    fn toggle_preview(&mut self, _: &TogglePreview, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.preview_on = !self.preview_on;
        self.preview = None;
        let saved = std::fs::create_dir_all(fsops::config_dir()).and_then(|()| {
            std::fs::write(
                &self.preview_file,
                if self.preview_on { "on\n" } else { "off\n" },
            )
        });
        match saved {
            Ok(()) => {
                self.note = Some(if self.preview_on {
                    "Preview on".into()
                } else {
                    "Preview off".into()
                });
                self.error = None;
            }
            Err(err) => self.error = Some(format!("Saving preview setting: {err}")),
        }
        cx.notify();
    }

    /// Start reading the row under the cursor when the pane shows something else.
    fn sync_preview(&mut self, cx: &mut Context<Self>) {
        let Some(info) = self.listing.cursor_info() else {
            self.preview = None;
            return;
        };
        let path = info.path.to_path_buf();
        let modified = info.modified;
        let show_hidden = self.listing.show_hidden;
        if self.preview.as_ref().is_some_and(|have| {
            have.path == path && have.modified == modified && have.show_hidden == show_hidden
        }) {
            return;
        }
        self.preview = Some(PreviewState {
            path: path.clone(),
            modified,
            show_hidden,
            data: None,
            local: None,
        });
        self.preview_scroll.set_offset(Point::default());
        if cloud::is_remote(&path) {
            self.load_mega_preview(path, modified, cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            if preview::is_heif(&path) {
                // Converting takes a moment: only for the photo the cursor
                // rests on, not every photo it passes.
                let photo = path.clone();
                if !executor.spawn(async move { preview::heif_ready(&photo) }).await {
                    executor.timer(Duration::from_millis(120)).await;
                }
                let current = this
                    .update(cx, |this, _| {
                        this.preview
                            .as_ref()
                            .is_some_and(|state| state.path == path && state.modified == modified)
                    })
                    .unwrap_or(false);
                if !current {
                    return;
                }
            }
            let target = path.clone();
            let data = executor
                .spawn(async move { preview::load(&target, show_hidden) })
                .await;
            this.update(cx, |this, cx| {
                // The cursor may have moved on while this was read.
                if let Some(state) = this.preview.as_mut() {
                    if state.path == path && state.modified == modified {
                        state.data = Some(data);
                        state.local = Some(path.clone());
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn toggle_usage(&mut self, _: &ToggleUsage, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.usage_on = !self.usage_on;
        if self.usage_on {
            // Largest first, so the red rows are on top.
            self.listing.sort = SortKey::Size;
            self.listing.ascending = false;
            if cloud::is_remote(&self.cwd) {
                self.reload(cx, true);
            }
            self.apply_usage_to_listing();
            self.listing.refilter();
            self.scan_sizes(cx);
            self.note = Some("Disk usage on".into());
        } else {
            self.stop_usage_scans();
            for entry in &mut self.listing.entries {
                if entry.kind == Kind::Dir {
                    entry.size = None;
                }
            }
            self.listing.refilter();
            self.note = Some("Disk usage off".into());
        }
        self.error = None;
        self.reveal(cx);
    }

    /// Fill folder sizes from the cache.
    fn apply_usage(&self, entries: &mut [model::Entry]) {
        if !self.usage_on {
            return;
        }
        for entry in entries.iter_mut().filter(|entry| entry.kind == Kind::Dir) {
            if let Some(Measure::Bytes(bytes)) = self.usage_cache.get(&entry.path) {
                entry.size = Some(*bytes);
            }
        }
    }

    fn apply_usage_to_listing(&mut self) {
        let mut entries = std::mem::take(&mut self.listing.entries);
        self.apply_usage(&mut entries);
        self.listing.entries = entries;
    }

    /// Stop the walks in flight. Sizes already measured stay cached.
    fn stop_usage_scans(&mut self) {
        self.usage_cancel.store(true, Ordering::Relaxed);
        self.usage_cancel = Arc::new(AtomicBool::new(false));
        self.usage_pending.clear();
    }

    /// Forget every measured size, for after a refresh or a file operation.
    fn reset_usage(&mut self) {
        self.stop_usage_scans();
        self.usage_cache.clear();
    }

    /// Measure the folders of the current listing that have no size yet. A few
    /// workers take them one by one, so directory reads still get a thread.
    fn scan_sizes(&mut self, cx: &mut Context<Self>) {
        if !self.usage_on {
            return;
        }
        if cloud::is_remote(&self.cwd) {
            // The MEGA listing already carries folder sizes from the tree.
            return;
        }
        let todo: Vec<PathBuf> = self
            .listing
            .entries
            .iter()
            .filter(|entry| entry.kind == Kind::Dir)
            .filter(|entry| !self.usage_cache.contains_key(&entry.path))
            .filter(|entry| !self.usage_pending.contains(&entry.path))
            .map(|entry| entry.path.clone())
            .collect();
        if todo.is_empty() {
            return;
        }
        self.usage_pending.extend(todo.iter().cloned());
        let workers = std::thread::available_parallelism()
            .map(|n| n.get() / 2)
            .unwrap_or(1)
            .clamp(1, 4);
        let mut chunks: Vec<Vec<PathBuf>> = vec![Vec::new(); workers];
        for (ix, dir) in todo.into_iter().enumerate() {
            chunks[ix % workers].push(dir);
        }
        for chunk in chunks.into_iter().filter(|chunk| !chunk.is_empty()) {
            let cancel = self.usage_cancel.clone();
            cx.spawn(async move |this, cx| {
                for dir in chunk {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let executor = cx.background_executor().clone();
                    let target = dir.clone();
                    let flag = cancel.clone();
                    let measure = executor
                        .spawn(async move { usage::tree_size(&target, &flag) })
                        .await;
                    let alive = this.update(cx, |this, cx| {
                        if cancel.load(Ordering::Relaxed) || measure == Measure::Cancelled {
                            return;
                        }
                        this.usage_pending.remove(&dir);
                        this.usage_cache.insert(dir.clone(), measure);
                        if let Measure::Bytes(bytes) = measure {
                            if let Some(entry) = this
                                .listing
                                .entries
                                .iter_mut()
                                .find(|entry| entry.path == dir)
                            {
                                entry.size = Some(bytes);
                                if this.listing.sort == SortKey::Size {
                                    this.listing.refilter();
                                }
                            }
                        }
                        cx.notify();
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// The largest size among the visible rows, which is what red means.
    fn usage_max(&self) -> u64 {
        self.listing
            .rows
            .iter()
            .filter_map(|row| match row {
                model::Row::Item(index) => self.listing.entries.get(*index)?.size,
                model::Row::Parent => None,
            })
            .max()
            .unwrap_or(0)
    }

    /// Wakes the view when MEGA's status or tree changes.
    fn spawn_mega_poll(&mut self, rx: async_channel::Receiver<()>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            if rx.recv().await.is_err() {
                break;
            }
            while rx.try_recv().is_ok() {}
            let alive = this.update(cx, |this, cx| this.on_mega_change(cx));
            if alive.is_err() {
                break;
            }
        })
        .detach();
    }

    fn on_mega_change(&mut self, cx: &mut Context<Self>) {
        let status = self.mega.status();
        let changed = status != self.mega_seen;
        self.mega_seen = status.clone();
        if changed {
            match &status {
                cloud::Status::Connecting => self.note = Some("Connecting to MEGA…".into()),
                cloud::Status::Loading => {
                    self.note = Some("Reading the MEGA file list…".into())
                }
                cloud::Status::Ready => {
                    self.note = Some("MEGA connected".into());
                    self.error = None;
                }
                cloud::Status::NeedsCode => self.note = None,
                cloud::Status::Failed(err) => {
                    self.error = Some(err.clone());
                    self.note = None;
                }
                cloud::Status::Off { .. } => self.note = Some("MEGA disconnected".into()),
            }
        }
        if cloud::is_remote(&self.cwd) {
            self.reload(cx, true);
        }
        // Any MEGA tab may now show something new.
        self.preview = None;
        cx.notify();
    }

    /// True when MEGA is connected. Otherwise starts connecting (from the
    /// keyring, or by asking for a login) and returns false, unless the tree
    /// is only still loading: then browsing waits for it.
    fn mega_ready(&mut self, target: &Path, cx: &mut Context<Self>) -> bool {
        match self.mega.status() {
            cloud::Status::Ready | cloud::Status::Connecting | cloud::Status::Loading => true,
            // A saved session resumes in the background. Go in and show it loading.
            _ if self.mega.connect() => true,
            _ => {
                // No session: ask for a login, then go to `target` once connected.
                self.pending_mega_login = true;
                self.mega_goto = Some(target.to_path_buf());
                cx.notify();
                false
            }
        }
    }

    fn reload_mega(&mut self, cx: &mut Context<Self>, preserve: bool) {
        self.generation += 1;
        let select = self.pending_select.clone();
        let preserve = preserve && select.is_none();
        self.free = self.mega.quota().map(|(used, total)| total.saturating_sub(used));
        match self.mega.status() {
            cloud::Status::Ready => {}
            cloud::Status::Connecting | cloud::Status::Loading => {
                self.listing.set_entries(Vec::new(), None, false);
                cx.notify();
                return;
            }
            // A saved session that was never tried this run: resume it. Only
            // from Off, so a failure is never retried on its own.
            cloud::Status::Off { saved: true } if self.mega.connect() => {
                self.listing.set_entries(Vec::new(), None, false);
                cx.notify();
                return;
            }
            status => {
                self.listing.set_entries(Vec::new(), None, false);
                // Say why: blocked, unreachable, list not read, session ended.
                self.error = Some(match status {
                    cloud::Status::Failed(reason) if reason.contains("blocked") => reason,
                    cloud::Status::Failed(reason) => {
                        format!("{reason}   Click MEGA in the sidebar to try again.")
                    }
                    _ => "MEGA is not connected. Click MEGA in the sidebar.".into(),
                });
                cx.notify();
                return;
            }
        }
        match self.mega.entries(&self.cwd, self.usage_on) {
            Some(entries) => {
                self.listing.set_entries(entries, select.as_deref(), preserve);
                if select.is_some() {
                    self.pending_select = None;
                }
                self.follow_cursor();
            }
            None => {
                // The folder went away on MEGA. Go up to what is left.
                let mut up = self.cwd.clone();
                while !cloud::is_root(&up) && self.mega.list(&up).is_none() {
                    up = up.parent().map(Path::to_path_buf).unwrap_or_else(cloud::root);
                }
                self.error = Some(format!("{} is no longer on MEGA", self.cwd.display()));
                self.cwd = up;
                self.listing.set_cwd(&self.cwd);
                if let Some(entries) = self.mega.entries(&self.cwd, self.usage_on) {
                    self.listing.set_entries(entries, None, false);
                }
            }
        }
        cx.notify();
    }

    /// Shows the running MEGA transfer in the status bar until it ends.
    fn watch_progress(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let started = std::time::Instant::now();
            let mut seen = false;
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(400))
                    .await;
                let go_on = this.update(cx, |this, cx| match this.active_progress().map(|p| p.text()) {
                    Some(text) => {
                        seen = true;
                        if this.error.is_none() {
                            this.note = Some(if this.can_cancel {
                                format!("{text}   esc cancels")
                            } else {
                                text
                            });
                            cx.notify();
                        }
                        true
                    }
                    // Wait a little for a transfer to start; stop once it ended.
                    None => !seen && started.elapsed().as_secs() < 3,
                });
                if !matches!(go_on, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Copy or move between MEGA and local folders, or within MEGA.
    /// `trash_sources`: after copying, move the sources to the (MEGA or
    /// desktop) trash, which is how a cut across the two ends.
    fn transfer_mega(
        &mut self,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        copy: bool,
        clear_cut: bool,
        cx: &mut Context<Self>,
    ) {
        let remote_sources = sources.iter().filter(|path| cloud::is_remote(path)).count();
        if remote_sources != 0 && remote_sources != sources.len() {
            self.error = Some("Paste MEGA items and local items separately".into());
            cx.notify();
            return;
        }
        let from_mega = remote_sources != 0;
        let to_mega = cloud::is_remote(&dest);
        let mega = Arc::clone(&self.mega);
        match (from_mega, to_mega) {
            (true, true) if copy => self.spawn_cancellable(cx, "Copying on MEGA…", clear_cut, move || {
                mega.copy_within(&sources, &dest)
            }),
            (true, true) => self.spawn_work(cx, "Moving on MEGA…", clear_cut, move || {
                mega.move_into(&sources, &dest)
            }),
            (true, false) => self.spawn_cancellable(cx, "Downloading from MEGA…", clear_cut, move || {
                let message = mega.download_into(&sources, &dest)?;
                if copy {
                    return Ok(message);
                }
                let gone: Vec<PathBuf> = sources
                    .iter()
                    .filter(|path| {
                        path.file_name()
                            .is_some_and(|name| dest.join(name).exists())
                    })
                    .cloned()
                    .collect();
                if !gone.is_empty() {
                    mega.trash(&gone)?;
                }
                Ok(format!("{message}, originals moved to MEGA's Rubbish Bin"))
            }),
            (false, true) => self.spawn_cancellable(cx, "Uploading to MEGA…", clear_cut, move || {
                let message = mega.upload_into(&sources, &dest)?;
                if copy {
                    return Ok(message);
                }
                for path in &sources {
                    let name = path.file_name().map(|name| name.to_string_lossy().into_owned());
                    if name.is_some_and(|name| mega.stat(&dest.join(name)).is_some()) {
                        fsops::trash(path)?;
                    }
                }
                Ok(format!("{message}, originals moved to the Trash"))
            }),
            (false, false) => unreachable!("transfer_mega without MEGA"),
        }
    }

    /// Local copies of MEGA files for a drag into another app. None, after
    /// starting the downloads, when some are not in the cache yet.
    fn mega_drag_files(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) -> Option<Vec<PathBuf>> {
        let mut local = Vec::new();
        let mut missing = Vec::new();
        for path in paths {
            let item = self.mega.stat(path)?;
            if item.is_dir {
                self.error = Some("Folders on MEGA can be dragged onto BeeFile folders only".into());
                cx.notify();
                return None;
            }
            let cache = cloud::cache_path(path);
            if std::fs::metadata(&cache).map(|meta| meta.len()).ok() == Some(item.size) {
                local.push(cache);
            } else {
                missing.push(path.clone());
            }
        }
        if missing.is_empty() {
            return Some(local);
        }
        let mega = Arc::clone(&self.mega);
        self.spawn_cancellable(cx, "Downloading for the drag…", false, move || {
            for path in &missing {
                mega.download_file(path, &cloud::cache_path(path))?;
            }
            Ok("Downloaded. Drag again to drop into the other app.".into())
        });
        None
    }

    /// Download a MEGA file into the cache and open it from there.
    fn open_mega_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let local = cloud::cache_path(&path);
        let size = self.mega.stat(&path).map(|item| item.size);
        let cached = size.is_some()
            && std::fs::metadata(&local).map(|meta| meta.len()).ok() == size;
        if cached {
            self.open_local_copy(&local, cx);
            return;
        }
        let linked = openers::file_extension(&path).is_some_and(|ext| self.openers.contains_key(&ext));
        if !linked && player::is_video(&path) {
            self.stream_mega(path, true, cx);
            return;
        }
        let mega = Arc::clone(&self.mega);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.note = Some(format!(
            "Downloading {name}{}…",
            size.map(|size| format!(" ({})", format::format_size(size)))
                .unwrap_or_default()
        ));
        self.error = None;
        cx.notify();
        self.watch_progress(cx);
        let task = tasks::start(format!("Downloading {name} to open it"));
        task.follow_transfer();
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let target = local.clone();
            let result = executor
                .spawn(async move { mega.download_file(&path, &target) })
                .await;
            task.finish_with(&result.clone().map(|()| "Downloaded".to_string()));
            this.update(cx, |this, cx| match result {
                Ok(()) => {
                    this.note = None;
                    this.open_local_copy(&local, cx);
                }
                Err(err) => {
                    this.error = Some(err);
                    this.note = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Play a MEGA movie without downloading it first. One API call asks
    /// where its bytes are; the player then reads what it needs.
    fn stream_mega(&mut self, path: PathBuf, full: bool, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.stream_opening, true) {
            return;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.note = Some(format!("Opening {name} from MEGA…"));
        self.error = None;
        self.menu = None;
        cx.notify();
        let mega = Arc::clone(&self.mega);
        let task = tasks::start(format!("Opening {name} from MEGA"));
        cx.spawn(async move |this, cx| {
            let target = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { mega.open_stream(&target) })
                .await;
            task.finish(match &result {
                Ok(_) => tasks::End::Done("Playing".into()),
                Err(err) => tasks::End::Failed(err.clone()),
            });
            this.update(cx, |this, cx| {
                this.stream_opening = false;
                this.note = None;
                match result {
                    Ok(open) => {
                        let key = path.to_string_lossy().into_owned();
                        this.show_player(&path, Media::Source { key, open }, full, cx);
                    }
                    Err(err) => this.error = Some(err),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Play a movie BeeFile encrypted (`.mkv.age`), local or on MEGA, without
    /// decrypting it to disk: the player reads through a decrypting layer.
    /// `typed` is a password just asked for; without it the saved one is tried.
    fn play_encrypted(&mut self, path: PathBuf, full: bool, typed: Option<String>, cx: &mut Context<Self>) {
        let asked = typed.is_some();
        let Some(password) = typed.or_else(|| self.saved_password.clone()) else {
            self.pending_play_prompt = Some((path, full));
            cx.notify();
            return;
        };
        if std::mem::replace(&mut self.stream_opening, true) {
            return;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.note = Some(format!("Opening {name}…"));
        self.error = None;
        self.menu = None;
        cx.notify();
        let task = tasks::start(format!("Opening encrypted {name}"));
        let kept = self
            .play_base
            .as_ref()
            .filter(|(have, _)| *have == path)
            .map(|(_, base)| Arc::clone(base));
        let mega = Arc::clone(&self.mega);
        cx.spawn(async move |this, cx| {
            let target = path.clone();
            let secret = password.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let base = match kept {
                        Some(base) => base,
                        None => encrypted_base(&mega, &target)?,
                    };
                    // Reads the file's header and checks the password.
                    let first = base().and_then(|source| crypt::open_source(source, &secret));
                    Ok::<_, String>((base, first))
                })
                .await;
            task.finish(match &result {
                Ok((_, Ok(_))) => tasks::End::Done("Playing".into()),
                Ok((_, Err(err))) | Err(err) => tasks::End::Failed(err.clone()),
            });
            this.update(cx, |this, cx| {
                this.stream_opening = false;
                this.note = None;
                match result {
                    Err(err) => this.error = Some(err),
                    Ok((base, Err(err))) if err == crypt::WRONG_PASSWORD => {
                        this.error = Some(if asked {
                            "Wrong password. Type it again, or Esc.".into()
                        } else {
                            "The saved password does not open this movie. Type its password.".into()
                        });
                        this.play_base = Some((path.clone(), base));
                        this.pending_play_prompt = Some((path, full));
                    }
                    Ok((_, Err(err))) => this.error = Some(err),
                    Ok((base, Ok(first))) => {
                        this.play_base = None;
                        // mpv usually opens the source once: it gets the one
                        // already opened. A later open derives the key again.
                        let first = std::sync::Mutex::new(Some(first));
                        let open: SourceFactory = Arc::new(move || match first.lock().unwrap().take() {
                            Some(source) => Ok(source),
                            None => crypt::open_source(base()?, &password),
                        });
                        let key = path.to_string_lossy().into_owned();
                        this.show_player(&path, Media::Source { key, open }, full, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Open the player on `media`: over the whole window, or in the preview
    /// pane for the row at `path`.
    fn show_player(&mut self, path: &Path, media: Media, full: bool, cx: &mut Context<Self>) {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let palette = self.palette;
        self.retired_players
            .extend(self.pane_player.take().map(|(_, view)| view));
        let view = cx.new(|cx| PlayerView::new(media, name, palette, full, false, cx));
        if full {
            self.set_player(view, cx);
        } else {
            self.pane_player = Some((path.to_path_buf(), view));
        }
        self.menu = None;
        cx.notify();
    }

    fn set_player(&mut self, view: Entity<PlayerView>, cx: &mut Context<Self>) {
        self.retired_players.extend(self.player.take());
        self.player_events = Some(cx.subscribe(&view, |this, _, _: &PlayerEvent, cx| {
            this.retired_players.extend(this.player.take());
            this.player_events = None;
            this.focus_list = true;
            cx.notify();
        }));
        self.player = Some(view);
        self.focus_player = true;
    }

    /// A movie already playing in the pane moves to the whole window as it
    /// is, rather than starting again. False when the pane is not playing `path`.
    fn promote_pane_player(&mut self, path: &Path, cx: &mut Context<Self>) -> bool {
        let playing = self
            .pane_player
            .as_ref()
            .is_some_and(|(have, view)| have == path && view.read(cx).started());
        if !playing {
            return false;
        }
        let (_, view) = self.pane_player.take().expect("checked above");
        view.update(cx, |view, cx| view.make_full(cx));
        self.set_player(view, cx);
        self.menu = None;
        cx.notify();
        true
    }

    /// Shift-P: play or pause the movie in the preview pane.
    /// Photos listed here, in the order of the list and through its filter;
    /// only the marked ones when several are marked.
    fn slides(&self) -> Vec<PathBuf> {
        let all: Vec<PathBuf> = (0..self.listing.len())
            .filter_map(|ix| self.listing.info(ix))
            .filter(|info| info.kind != Kind::Dir && slideshow::is_photo(info.path))
            .map(|info| info.path.to_path_buf())
            .collect();
        let marked: Vec<PathBuf> = all.iter().filter(|path| self.marks.contains(*path)).cloned().collect();
        if marked.len() > 1 { marked } else { all }
    }

    fn start_slideshow(&mut self, _: &StartSlideshow, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() || self.properties.is_some() || self.player.is_some() || self.slideshow.is_some() {
            return;
        }
        let photos = self.slides();
        if photos.is_empty() {
            self.note = Some("No photos in this folder for a slideshow".into());
            cx.notify();
            return;
        }
        let start = self.listing.cursor_info().map(|info| info.path.to_path_buf());
        let (mega, palette) = (Arc::clone(&self.mega), self.palette);
        let view = cx.new(|cx| Slideshow::new(photos, start.as_deref(), mega, palette, window, cx));
        let events = cx.subscribe(&view, |this, _, event: &SlideshowEvent, cx| {
            let SlideshowEvent::Close(last) = event;
            this.retired_slideshow = this.slideshow.take().map(|(view, _)| view);
            this.focus_list = true;
            // The cursor goes to the photo last shown.
            let row = last
                .as_ref()
                .and_then(|last| (0..this.listing.len()).find(|ix| this.listing.row_path(*ix) == Some(last)));
            if let Some(ix) = row {
                this.listing.move_to(ix);
                this.follow_cursor();
            }
            cx.notify();
        });
        view.read(cx).focus_handle().focus(window);
        self.slideshow = Some((view, events));
        self.menu = None;
        self.help = false;
        self.tasks_on = false;
        cx.notify();
    }

    fn play_in_pane(&mut self, _: &PlayInPane, _: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        if let Some((_, view)) = &self.pane_player {
            view.update(cx, |view, cx| {
                view.toggle_pause();
                cx.notify();
            });
            return;
        }
        // A MEGA movie or an encrypted one has no still in the pane: nothing
        // is read until asked.
        let movie = self
            .preview
            .as_ref()
            .filter(|state| self.preview_on && matches!(state.data, Some(Preview::Video)))
            .map(|state| state.path.clone());
        match movie {
            Some(path) if crypt::is_encrypted_movie(&path) => self.play_encrypted(path, false, None, cx),
            Some(path) if cloud::is_remote(&path) => self.stream_mega(path, false, cx),
            _ => {
                self.note = Some("Shift-P plays the movie under the cursor in the preview pane (v)".into());
                self.error = None;
                cx.notify();
            }
        }
    }

    /// Keep the pane's player on the movie under the cursor, with a still
    /// from it, and stop it when the pane shows something else.
    fn sync_pane_player(&mut self, show: bool, cx: &mut Context<Self>) {
        let state = self.preview.as_ref().filter(|_| show);
        // While a row is still being read, what is there stays.
        if state.is_some_and(|state| state.data.is_none()) {
            return;
        }
        let movie = state.filter(|state| matches!(state.data, Some(Preview::Video)));
        let keep = match (&self.pane_player, movie) {
            (Some((have, _)), Some(state)) => *have == state.path,
            (None, None) => true,
            _ => false,
        };
        if keep {
            return;
        }
        self.retired_players
            .extend(self.pane_player.take().map(|(_, view)| view));
        // No still for an encrypted movie: it would need the password.
        let Some((path, local)) = movie
            .filter(|state| !crypt::is_encrypted_movie(&state.path))
            .and_then(|state| Some((state.path.clone(), state.local.clone()?)))
        else {
            return;
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let palette = self.palette;
        let view = cx.new(|cx| PlayerView::new(Media::File(local), name, palette, false, true, cx));
        self.pane_player = Some((path, view));
    }

    fn open_local_copy(&mut self, local: &Path, cx: &mut Context<Self>) {
        let spec = openers::file_extension(local).and_then(|ext| self.openers.get(&ext).cloned());
        if spec.is_none() && player::is_video(local) {
            self.show_player(local, Media::File(local.to_path_buf()), true, cx);
            return;
        }
        let result = match &spec {
            Some(spec) => openers::launch_spec(spec, local),
            None => fsops::open_with_system(local),
        };
        if let Err(err) = result {
            self.error = Some(err);
        }
        cx.notify();
    }

    /// The preview for a MEGA path: a folder from the tree, a small file
    /// downloaded into the cache first.
    fn load_mega_preview(
        &mut self,
        path: PathBuf,
        modified: Option<std::time::SystemTime>,
        cx: &mut Context<Self>,
    ) {
        let mega = Arc::clone(&self.mega);
        let show_hidden = self.listing.show_hidden;
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            // Only download for the file the cursor rests on, not every file
            // it passes on the way.
            executor.timer(std::time::Duration::from_millis(350)).await;
            let current = this
                .update(cx, |this, _| {
                    this.preview
                        .as_ref()
                        .is_some_and(|state| state.path == path && state.modified == modified)
                })
                .unwrap_or(false);
            if !current {
                return;
            }
            let target = path.clone();
            let (data, local) = executor
                .spawn(async move { mega_preview(&mega, &target, show_hidden) })
                .await;
            this.update(cx, |this, cx| {
                if let Some(state) = this.preview.as_mut() {
                    if state.path == path && state.modified == modified {
                        state.data = Some(data);
                        state.local = local;
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn mega_menu(&self, panel: gpui::Stateful<gpui::Div>, path: &Path, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let c = self.palette;
        if cloud::is_root(path) {
            let panel = if self.in_cwd(path) {
                self.new_items(panel, cx).child(menu_rule(c.line))
            } else {
                panel
            };
            return self.mega_account_items(panel, cx);
        }
        let item = self.mega.stat(path);
        let mut panel = panel;
        if let Some(item) = item.filter(|item| !cloud::is_root(&item.path)) {
            let copy_path = path.to_path_buf();
            let open_path = path.to_path_buf();
            let cut_path = path.to_path_buf();
            let rename_path = path.to_path_buf();
            let trash_path = path.to_path_buf();
            let props_path = path.to_path_buf();
            let scramble_path = path.to_path_buf();
            let unscramble_path = path.to_path_buf();
            panel = panel
                .child(menu_action(
                    "mega-open",
                    if item.is_dir {
                        "Open".to_string()
                    } else {
                        "Download and open  ·  Enter".to_string()
                    },
                    c.select,
                    cx,
                    move |this, window, cx| {
                        this.menu = None;
                        if cloud::is_remote(&open_path) && this.mega.list(&open_path).is_some() {
                            this.navigate(open_path.clone(), true, None, window, cx);
                        } else {
                            this.open_mega_file(open_path.clone(), cx);
                        }
                    },
                ))
                .child(menu_action(
                    "mega-copy",
                    "Copy  ·  y".to_string(),
                    c.select,
                    cx,
                    move |this, _window, cx| {
                        this.menu = None;
                        let paths = if this.marks.contains(&copy_path) {
                            this.action_owned()
                        } else {
                            vec![copy_path.clone()]
                        };
                        let count = paths.len();
                        this.clipboard = Some(Clip::Copy(paths));
                        this.note = Some(format!("Copied {count} from MEGA. Paste with p."));
                        this.error = None;
                        cx.notify();
                    },
                ))
                .child(menu_action(
                    "mega-cut",
                    "Cut  ·  x".to_string(),
                    c.select,
                    cx,
                    move |this, _window, cx| {
                        this.menu = None;
                        let paths = this.mega_menu_paths(&cut_path);
                        let count = paths.len();
                        this.clipboard = Some(Clip::Cut(paths));
                        this.note = Some(format!("Cut {count}"));
                        this.error = None;
                        cx.notify();
                    },
                ))
                .child(menu_action(
                    "mega-rename",
                    "Rename  ·  r".to_string(),
                    c.select,
                    cx,
                    move |this, window, cx| {
                        this.menu = None;
                        let name = rename_path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let cursor = model::extension_cursor(&name);
                        let from = rename_path.clone();
                        this.open_prompt(PromptKind::Rename { from }, name, cursor, window, cx);
                    },
                ))
                .child(menu_action(
                    "mega-trash",
                    "Move to Rubbish Bin  ·  d".to_string(),
                    c.select,
                    cx,
                    move |this, window, cx| {
                        this.menu = None;
                        let paths = this.mega_menu_paths(&trash_path);
                        this.open_prompt(PromptKind::Trash { paths }, String::new(), 0, window, cx);
                    },
                ))
                .child(menu_action(
                    "mega-scramble",
                    if item.is_dir {
                        "Scramble names on MEGA, with all inside".to_string()
                    } else {
                        "Scramble name on MEGA".to_string()
                    },
                    c.select,
                    cx,
                    move |this, window, cx| {
                        this.menu = None;
                        let paths = this.mega_menu_paths(&scramble_path);
                        this.scramble_items(paths, true, window, cx);
                    },
                ))
                .child(menu_action(
                    "mega-unscramble",
                    if item.is_dir {
                        "Unscramble names on MEGA, with all inside".to_string()
                    } else {
                        "Unscramble name on MEGA".to_string()
                    },
                    c.select,
                    cx,
                    move |this, window, cx| {
                        this.menu = None;
                        let paths = this.mega_menu_paths(&unscramble_path);
                        this.scramble_items(paths, false, window, cx);
                    },
                ))
                .child(menu_action(
                    "mega-properties",
                    "Properties  ·  i".to_string(),
                    c.select,
                    cx,
                    move |this, window, cx| this.open_properties(props_path.clone(), window, cx),
                ))
                .child(menu_rule(c.line));
        }
        if self.in_cwd(path) {
            panel = self.new_items(panel, cx).child(menu_rule(c.line));
        }
        self.mega_account_items(panel, cx)
    }

    /// Turn scrambling of new MEGA names on or off. On needs a saved
    /// password: without one, ask for it first.
    fn toggle_scramble(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on = !self.scramble_names;
        if on && self.saved_password.is_none() {
            self.note = Some("Scrambled names need a password. Choose one; it is saved in the keyring.".into());
            let kind = PromptKind::NamesPassword { paths: Vec::new(), turn_on: true };
            self.open_prompt(kind, String::new(), 0, window, cx);
            return;
        }
        match names::set_scramble(on) {
            Ok(()) => {
                self.scramble_names = on;
                self.error = None;
                self.note = Some(if on {
                    "New files and folders on MEGA get scrambled names. BeeFile shows them readable. \
                     Existing ones: right-click, Scramble."
                        .into()
                } else {
                    "New names on MEGA stay readable. Scrambled ones stay scrambled.".into()
                });
            }
            Err(err) => self.error = Some(format!("Could not save the setting: {err}")),
        }
        cx.notify();
    }

    /// Scramble or unscramble the names of MEGA items and all inside them.
    fn scramble_items(&mut self, paths: Vec<PathBuf>, scramble: bool, window: &mut Window, cx: &mut Context<Self>) {
        if scramble && self.saved_password.is_none() {
            self.note = Some("Scrambled names need a password. Choose one; it is saved in the keyring.".into());
            let kind = PromptKind::NamesPassword { paths, turn_on: false };
            self.open_prompt(kind, String::new(), 0, window, cx);
            return;
        }
        let mega = Arc::clone(&self.mega);
        let label = if scramble { "Scrambling names on MEGA…" } else { "Unscrambling names on MEGA…" };
        self.spawn_cancellable(cx, label, false, move || mega.set_scrambled(&paths, scramble));
    }

    /// The marked items when the menu's item is one of them, else that item.
    fn mega_menu_paths(&self, path: &Path) -> Vec<PathBuf> {
        if self.marks.contains(path) {
            self.action_owned()
        } else {
            vec![path.to_path_buf()]
        }
    }

    /// The menu is for the current folder or something listed in it, so
    /// "New folder" there means here. Not from the sidebar or breadcrumbs.
    fn in_cwd(&self, path: &Path) -> bool {
        path == self.cwd || path.parent() == Some(self.cwd.as_path())
    }

    /// "New folder" and "New file" in the current folder, for the menus.
    fn new_items(&self, panel: gpui::Stateful<gpui::Div>, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let c = self.palette;
        panel
            .child(menu_action(
                "context-menu-new-dir",
                "New folder  ·  Shift-N".to_string(),
                c.select,
                cx,
                |this, window, cx| {
                    this.menu = None;
                    this.open_prompt(PromptKind::NewDir, String::new(), 0, window, cx);
                },
            ))
            .child(menu_action(
                "context-menu-new-file",
                "New file  ·  n".to_string(),
                c.select,
                cx,
                |this, window, cx| {
                    this.menu = None;
                    this.open_prompt(PromptKind::NewFile, String::new(), 0, window, cx);
                },
            ))
    }

    fn mega_account_items(&self, panel: gpui::Stateful<gpui::Div>, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let c = self.palette;
        match self.mega.status() {
            cloud::Status::Ready | cloud::Status::Loading | cloud::Status::Connecting => panel
                .child(menu_action(
                    "mega-refresh",
                    "Read the MEGA file list again".to_string(),
                    c.select,
                    cx,
                    |this, _window, cx| {
                        this.menu = None;
                        this.reread_mega(cx);
                        cx.notify();
                    },
                ))
                .child(menu_action(
                    "mega-scramble-setting",
                    if self.scramble_names {
                        "✓ Scramble names of new items on MEGA".to_string()
                    } else {
                        "Scramble names of new items on MEGA".to_string()
                    },
                    c.select,
                    cx,
                    |this, window, cx| {
                        this.menu = None;
                        this.toggle_scramble(window, cx);
                    },
                ))
                .child(menu_action(
                    "mega-logout",
                    "Disconnect MEGA and log out".to_string(),
                    c.select,
                    cx,
                    |this, window, cx| {
                        this.menu = None;
                        this.mega.logout();
                        if cloud::is_remote(&this.cwd) {
                            let home = this.home.clone();
                            this.navigate(home, true, None, window, cx);
                        }
                        cx.notify();
                    },
                )),
            _ => panel.child(menu_action(
                "mega-login",
                "Connect to MEGA".to_string(),
                c.select,
                cx,
                |this, window, cx| {
                    this.menu = None;
                    this.navigate(cloud::root(), true, None, window, cx);
                },
            )),
        }
        .child(menu_action(
            "mega-vpn-setting",
            if self.mega_vpn {
                "✓ MEGA only through Mullvad VPN".to_string()
            } else {
                "MEGA only through Mullvad VPN".to_string()
            },
            c.select,
            cx,
            |this, _window, cx| {
                this.menu = None;
                this.toggle_mega_vpn(cx);
            },
        ))
    }

    /// Send MEGA's traffic only through Mullvad, or the usual way again.
    /// A connected MEGA switches at once: a new client, the same session.
    fn toggle_mega_vpn(&mut self, cx: &mut Context<Self>) {
        let on = !self.mega_vpn;
        if let Err(err) = vpn::set_enabled(on) {
            self.error = Some(format!("Could not save the setting: {err}"));
            cx.notify();
            return;
        }
        self.mega_vpn = on;
        self.error = None;
        let connected = matches!(
            self.mega.status(),
            cloud::Status::Ready | cloud::Status::Loading | cloud::Status::Connecting
        );
        self.note = Some(match (on, connected) {
            (true, true) => "MEGA now goes only through Mullvad VPN. Connecting Mullvad if needed…".into(),
            (true, false) => "MEGA will go only through Mullvad VPN. BeeFile connects Mullvad when it connects to MEGA.".into(),
            (false, _) => "MEGA traffic goes the usual way again. Mullvad stays as it is.".into(),
        });
        if connected {
            self.mega.renew_client();
        }
        cx.notify();
    }

    fn show_properties(&mut self, _: &ShowProperties, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let Some(info) = self.listing.cursor_info() else {
            return;
        };
        let path = info.path.to_path_buf();
        self.open_properties(path, window, cx);
    }

    fn open_properties(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        if cloud::is_remote(&path) {
            let Some(props) = self.mega.properties(&path) else {
                self.error = Some(format!("Not on MEGA: {}", path.display()));
                cx.notify();
                return;
            };
            // Sizes come from the file list, so the folder total is instant.
            let usage = if props.is_dir { self.mega.usage(&path) } else { None };
            self.properties = Some(PropsDialog { props, usage });
            self.props_focus.focus(window);
            cx.notify();
            return;
        }
        let props = match props::inspect(&path, &self.home) {
            Ok(props) => props,
            Err(err) => {
                self.error = Some(err);
                self.note = None;
                cx.notify();
                return;
            }
        };
        let walk = props.is_dir.then(|| props.path.clone());
        self.properties = Some(PropsDialog { props, usage: None });
        self.props_focus.focus(window);
        cx.notify();
        let Some(dir) = walk else {
            return;
        };
        let shown = format::display_path(&dir, &self.home);
        let task = tasks::start(format!("Measuring {shown} for Properties"));
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let target = dir.clone();
            let usage = executor
                .spawn(async move { props::folder_usage(&target) })
                .await;
            task.finish(tasks::End::Done("Measured".into()));
            this.update(cx, |this, cx| {
                // The dialog may have closed, or moved on to another path.
                if let Some(dialog) = this.properties.as_mut() {
                    if dialog.props.path == dir {
                        dialog.usage = Some(usage);
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn close_properties(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.properties = None;
        self.focus.focus(window);
        cx.notify();
    }

    fn favorite_entries(&self) -> Vec<(String, PathBuf)> {
        let names: Vec<String> = self
            .favorites
            .iter()
            .map(|path| folder_label(path, &self.home))
            .collect();
        let mut counts = std::collections::BTreeMap::<String, usize>::new();
        for name in &names {
            *counts.entry(name.clone()).or_insert(0) += 1;
        }
        self.favorites
            .iter()
            .zip(names)
            .map(|(path, name)| {
                let label = if counts[&name] > 1 {
                    match path.parent().and_then(|parent| parent.file_name()) {
                        Some(parent) => format!("{}/{}", parent.to_string_lossy(), name),
                        None => path.display().to_string(),
                    }
                } else {
                    name
                };
                (label, path.clone())
            })
            .collect()
    }

    /// Swap the active tab's fields with the parked tab at `ix`.
    fn swap_tab(&mut self, ix: usize) {
        let tab = &mut self.tabs[ix];
        std::mem::swap(&mut self.cwd, &mut tab.cwd);
        std::mem::swap(&mut self.listing, &mut tab.listing);
        std::mem::swap(&mut self.marks, &mut tab.marks);
        std::mem::swap(&mut self.scroll, &mut tab.scroll);
        std::mem::swap(&mut self.back, &mut tab.back);
        std::mem::swap(&mut self.forward, &mut tab.forward);
        std::mem::swap(&mut self.pending_select, &mut tab.pending_select);
        std::mem::swap(&mut self.free, &mut tab.free);
    }

    fn tab_cwd(&self, ix: usize) -> &Path {
        if ix == self.active_tab {
            &self.cwd
        } else {
            &self.tabs[ix].cwd
        }
    }

    fn switch_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix == self.active_tab || ix >= self.tabs.len() {
            return;
        }
        if self.prompt.is_some() {
            self.close_prompt(true, window);
        }
        self.stop_usage_scans();
        self.swap_tab(self.active_tab);
        self.active_tab = ix;
        self.swap_tab(ix);
        self.menu = None;
        self.help = false;
        self.tasks_on = false;
        self.error = None;
        self.last_click = None;
        self.focus.focus(window);
        self.listing.set_cwd(&self.cwd);
        self.arm_watcher();
        self.set_title(window);
        // Parked tabs are not watched. Read the folder again on the way in.
        self.reload(cx, true);
        cx.notify();
    }

    /// Open `path` in a new tab right after the active one.
    fn open_tab(
        &mut self,
        path: PathBuf,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = if cloud::is_remote(&path) {
            path
        } else {
            std::fs::canonicalize(&path).unwrap_or(path)
        };
        if !cloud::is_remote(&path) && !path.is_dir() {
            self.error = Some(format!("Not a directory: {}", path.display()));
            cx.notify();
            return;
        }
        let ix = self.active_tab + 1;
        self.tabs.insert(ix, Tab::new(path, &self.listing));
        self.menu = None;
        if activate {
            self.switch_tab(ix, window, cx);
        } else {
            cx.notify();
        }
    }

    fn close_tab_at(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() < 2 || ix >= self.tabs.len() {
            return;
        }
        if ix == self.active_tab {
            let next = if ix + 1 < self.tabs.len() {
                ix + 1
            } else {
                ix - 1
            };
            self.switch_tab(next, window, cx);
        }
        self.tabs.remove(ix);
        if ix < self.active_tab {
            self.active_tab -= 1;
        }
        self.menu = None;
        cx.notify();
    }

    fn new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.open_tab(self.cwd.clone(), true, window, cx);
    }

    fn open_in_tab(&mut self, _: &OpenInTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let Some(info) = self.listing.cursor_info() else {
            return;
        };
        let path = info.path.to_path_buf();
        if info.is_parent || info.kind == Kind::Dir || path.is_dir() {
            self.open_tab(path, true, window, cx);
        }
    }

    fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        self.close_tab_at(self.active_tab, window, cx);
    }

    fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let ix = (self.active_tab + 1) % self.tabs.len();
        self.switch_tab(ix, window, cx);
    }

    fn prev_tab(&mut self, _: &PrevTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing() {
            return;
        }
        let ix = (self.active_tab + self.tabs.len() - 1) % self.tabs.len();
        self.switch_tab(ix, window, cx);
    }

    fn sort_arrow(&self, key: SortKey) -> &'static str {
        if self.listing.sort != key {
            return "";
        }
        if self.listing.ascending {
            " ↑"
        } else {
            " ↓"
        }
    }
}

impl Render for Browser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ate_key = false;
        // The pane takes about 40% of the space beside the sidebar, and only
        // when the file list keeps enough room for its names.
        // A width set by dragging wins, but the list always keeps LIST_MIN.
        let viewport_w = window.viewport_size().width;
        self.sidebar_w = self.sidebar_w.clamp(
            px(SIDEBAR_MIN),
            px(SIDEBAR_MAX).min((viewport_w - px(LIST_MIN)).max(px(SIDEBAR_MIN))),
        );
        let beside = (viewport_w - self.sidebar_w).max(px(0.));
        let pane_w = self
            .preview_w
            .unwrap_or_else(|| (beside * 0.42).clamp(px(300.), px(720.)))
            .min(beside - px(LIST_MIN));
        let show_preview = self.preview_on && !self.help && !self.tasks_on && pane_w >= px(PREVIEW_MIN);
        if show_preview {
            self.sync_preview(cx);
        }
        self.sync_pane_player(show_preview && self.player.is_none() && self.slideshow.is_none(), cx);
        if let Some(view) = self.retired_slideshow.take() {
            view.update(cx, |view, _| view.release(window));
        }
        for view in std::mem::take(&mut self.retired_players) {
            view.update(cx, |view, _| view.release(window));
        }
        if std::mem::take(&mut self.focus_list) && self.player.is_none() {
            self.focus.focus(window);
        }
        let palette = self.palette;
        for view in self.player.iter().chain(self.pane_player.iter().map(|(_, view)| view)) {
            view.update(cx, |view, _| view.set_palette(palette));
        }
        if let Some((view, _)) = &self.slideshow {
            view.update(cx, |view, _| view.set_palette(palette));
        }
        if std::mem::take(&mut self.focus_player) {
            if let Some(view) = &self.player {
                view.read(cx).focus_handle().focus(window);
            }
        }
        if self.prompt.is_none() {
            if let Some((path, full)) = self.pending_play_prompt.take() {
                self.open_prompt(PromptKind::PlayPassword { path, full }, String::new(), 0, window, cx);
            } else if let Some(transfer) = self.pending_encrypt.take() {
                self.open_prompt(PromptKind::EncryptPassword(transfer), String::new(), 0, window, cx);
            }
        }
        if self.prompt.is_none() {
            if std::mem::take(&mut self.pending_mega_login) {
                self.open_prompt(PromptKind::MegaEmail, String::new(), 0, window, cx);
            } else if self.mega.status() == cloud::Status::NeedsCode {
                if let Some((email, password)) = self.mega_login.take() {
                    self.note = Some("This account uses 2FA. Enter the 6-digit code.".into());
                    self.open_prompt(PromptKind::MegaCode { email, password }, String::new(), 0, window, cx);
                }
            }
        }
        match self.mega.status() {
            cloud::Status::Ready => {
                self.mega_login = None;
                if let Some(target) = self.mega_goto.take() {
                    self.navigate(target, true, None, window, cx);
                }
            }
            cloud::Status::Failed(_) | cloud::Status::Off { .. } => {
                self.mega_login = None;
                if self.prompt.is_none() {
                    self.mega_goto = None;
                }
            }
            _ => {}
        }
        let crumbs = format::crumbs(&self.cwd, &self.home);
        let menu = self.menu.clone();
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(self.palette.bg))
            .text_color(rgb(self.palette.text))
            .text_size(px(14.))
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<FileDrag>, window, cx| {
                    this.maybe_drag_out(event, window, cx);
                }),
            )
            .capture_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, _window, _cx| {
                this.outgoing_drag = None;
            }))
            .on_modifiers_changed(cx.listener(
                |_this, _: &gpui::ModifiersChangedEvent, window, cx| {
                    if cx.has_active_drag() {
                        window.refresh();
                    }
                },
            ))
            .on_action(cx.listener(Self::quit))
            .on_action(cx.listener(Self::open))
            .on_action(cx.listener(Self::go_parent))
            .on_action(cx.listener(Self::go_home))
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::go_forward))
            .on_action(cx.listener(Self::move_down))
            .on_action(cx.listener(Self::move_up))
            .on_action(cx.listener(Self::move_top))
            .on_action(cx.listener(Self::move_bottom))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::toggle_hidden))
            .on_action(cx.listener(Self::cycle_sort))
            .on_action(cx.listener(Self::toggle_sort_dir))
            .on_action(cx.listener(Self::cycle_theme))
            .on_action(cx.listener(Self::refresh))
            .on_action(cx.listener(Self::yank))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::paste_encrypted))
            .on_action(cx.listener(Self::copy_path))
            .on_action(cx.listener(Self::trash_action))
            .on_action(cx.listener(Self::delete_permanent))
            .on_action(cx.listener(Self::rename_action))
            .on_action(cx.listener(Self::new_file))
            .on_action(cx.listener(Self::new_dir))
            .on_action(cx.listener(Self::go_to))
            .on_action(cx.listener(Self::filter))
            .on_action(cx.listener(Self::toggle_help))
            .on_action(cx.listener(Self::toggle_tasks))
            .on_action(cx.listener(Self::import_phone))
            .on_action(cx.listener(Self::toggle_mark))
            .on_action(cx.listener(Self::mark_down))
            .on_action(cx.listener(Self::mark_up))
            .on_action(cx.listener(Self::mark_all))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::new_tab))
            .on_action(cx.listener(Self::open_in_tab))
            .on_action(cx.listener(Self::close_tab))
            .on_action(cx.listener(Self::next_tab))
            .on_action(cx.listener(Self::prev_tab))
            .on_action(cx.listener(Self::show_properties))
            .on_action(cx.listener(Self::toggle_usage))
            .on_action(cx.listener(Self::toggle_preview))
            .on_action(cx.listener(Self::play_in_pane))
            .on_action(cx.listener(Self::start_slideshow));
        if let Some(view) = &self.player {
            // The player has the whole window until it is closed.
            return root.child(view.clone());
        }
        if let Some((view, _)) = &self.slideshow {
            return root.child(view.clone());
        }
        if self.tabs.len() > 1 {
            root = root.child(self.render_tabs(cx));
        }
        root = root
            .child(self.render_path(crumbs, cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .child(self.render_sidebar(cx))
                    .child(self.divider(Divider::Sidebar, cx))
                    .child(self.render_main(cx))
                    .when(show_preview, |row| {
                        row.child(self.divider(Divider::Preview, cx))
                            .child(self.render_preview(pane_w, cx))
                    }),
            )
            .child(self.render_prompt(cx))
            .child(self.render_status(cx));
        if let Some(menu) = menu {
            root = root.child(self.menu_layer(menu, cx));
        }
        if self.properties.is_some() {
            root = root.child(self.properties_layer(cx));
        }
        if let Some(which) = self.divider_drag {
            root = root.child(self.divider_overlay(which, viewport_w, cx));
        }
        root
    }
}

impl Browser {
    /// Shown once there is more than one tab. Click switches, middle-click
    /// closes. Dragging over a tab switches to it, and a drop on the tab goes
    /// into its folder.
    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        let mut bar = div()
            .id("tabs")
            .flex()
            .items_end()
            .gap(px(2.))
            .px(px(8.))
            .pt(px(6.))
            .bg(rgb(c.bg))
            .border_b_1()
            .border_color(rgb(c.line))
            .overflow_x_scroll();
        for ix in 0..self.tabs.len() {
            let path = self.tab_cwd(ix).to_path_buf();
            let active = ix == self.active_tab;
            let label = folder_label(&path, &self.home);
            let close = div()
                .id(("tab-close", ix))
                .w(px(16.))
                .flex()
                .justify_center()
                .rounded(px(3.))
                .text_color(rgb(c.dim))
                .hover(|style| style.bg(rgb(c.select)).text_color(rgb(c.text)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.close_tab_at(ix, window, cx);
                    }),
                )
                .child("×");
            bar = bar.child(
                attach_drop(
                    div()
                        .id(("tab", ix))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .max_w(px(220.))
                        .pl(px(12.))
                        .pr(px(6.))
                        .py(px(5.))
                        .rounded_t(px(5.))
                        .cursor_pointer()
                        .bg(rgb(if active { c.panel } else { c.bg }))
                        .text_color(rgb(if active { c.accent } else { c.muted }))
                        .hover(move |style| {
                            if active {
                                style
                            } else {
                                style.bg(rgb(c.elevated))
                            }
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                this.switch_tab(ix, window, cx);
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Middle,
                            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                this.close_tab_at(ix, window, cx);
                            }),
                        )
                        // Holding a drag over a tab brings that tab forward, so
                        // the drop can land on one of its folders.
                        .on_drag_move(cx.listener(
                            move |this, event: &DragMoveEvent<FileDrag>, window, cx| {
                                if event.bounds.contains(&event.event.position) {
                                    this.switch_tab(ix, window, cx);
                                }
                            },
                        ))
                        .on_drag_move(cx.listener(
                            move |this, event: &DragMoveEvent<gpui::ExternalPaths>, window, cx| {
                                if event.bounds.contains(&event.event.position) {
                                    this.switch_tab(ix, window, cx);
                                }
                            },
                        )),
                    path,
                    true,
                    c.drop,
                    cx,
                )
                .child(
                    div()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(label),
                )
                .child(close),
            );
        }
        bar.child(
            div()
                .id("tab-new")
                .px(px(8.))
                .py(px(5.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_color(rgb(c.dim))
                .hover(|style| style.bg(rgb(c.elevated)).text_color(rgb(c.text)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.open_tab(this.cwd.clone(), true, window, cx);
                    }),
                )
                .child("+"),
        )
    }

    fn render_path(&self, crumbs: Vec<Crumb>, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        let mut row = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(2.))
            .px(px(12.))
            .py(px(8.))
            .bg(rgb(c.panel))
            .border_b_1()
            .border_color(rgb(c.line))
            .min_h(px(40.));
        for (index, crumb) in crumbs.into_iter().enumerate() {
            if index > 0 {
                row = row.child(div().text_color(rgb(c.dim)).child("/"));
            }
            let path = crumb.path.clone();
            let current = path == self.cwd;
            let click_path = path.clone();
            let tab_path = path.clone();
            let menu_path = path.clone();
            row = row.child(
                attach_drop(
                    div()
                        .id(("crumb", index))
                        .px(px(4.))
                        .py(px(2.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_color(rgb(if current { c.accent } else { c.text }))
                        .hover(|style| style.bg(rgb(c.elevated)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _event: &MouseDownEvent, window, cx| {
                                this.navigate(click_path.clone(), true, None, window, cx);
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Middle,
                            cx.listener(move |this, _event: &MouseDownEvent, window, cx| {
                                this.open_tab(tab_path.clone(), false, window, cx);
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                this.open_menu(menu_path.clone(), event.position, window, cx);
                                cx.stop_propagation();
                            }),
                        ),
                    path,
                    true,
                    c.drop,
                    cx,
                )
                .child(crumb.label),
            );
        }
        let photos = (0..self.listing.len())
            .filter_map(|ix| self.listing.info(ix))
            .any(|info| info.kind != Kind::Dir && slideshow::is_photo(info.path));
        if photos {
            row = row.child(div().flex_1()).child(
                div()
                    .id("slideshow")
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .whitespace_nowrap()
                    .text_size(px(12.))
                    .text_color(rgb(c.accent))
                    .hover(|style| style.bg(rgb(c.elevated)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _event: &MouseDownEvent, window, cx| {
                            this.start_slideshow(&StartSlideshow, window, cx);
                        }),
                    )
                    .child("▶ Slideshow"),
            );
        }
        row
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        // Block, not a column: a column shrinks these rows when the window is
        // short, and the labels pile up over the prompt. A scrollport keeps
        // each row its own height and moves the rest under the scrollbar.
        let mut list = div()
            .id("sidebar")
            .flex_1()
            .min_h(px(0.))
            .py(px(8.))
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll)
            .child(section_label("Places", c.dim));
        for (index, place) in self.places.iter().enumerate() {
            list = list.child(self.place_row(
                ("place", index),
                place.label.clone(),
                place.path.clone(),
                place.space,
                cx,
            ));
        }
        let favorites = self.favorite_entries();
        if !favorites.is_empty() {
            list = list.child(section_label("Favorites", c.dim));
            for (index, (label, path)) in favorites.into_iter().enumerate() {
                list = list.child(self.place_row(("fav", index), label, path, None, cx));
            }
        }
        list = list.child(section_label("Cloud", c.dim));
        let mega_space = self.mega.quota().map(|(used, total)| fsops::DiskSpace {
            used,
            avail: total.saturating_sub(used),
        });
        let mega_label = match self.mega.status() {
            cloud::Status::Connecting => "MEGA  ·  connecting…".to_string(),
            cloud::Status::Loading => "MEGA  ·  loading…".to_string(),
            _ => "MEGA".to_string(),
        };
        list = list.child(self.place_row("mega", mega_label, cloud::root(), mega_space, cx));
        if !self.phones.is_empty() {
            list = list.child(section_label("Phone", c.dim));
            for (index, phone) in self.phones.iter().enumerate() {
                let (open, import) = (phone.clone(), phone.clone());
                let import_label = if self.phone_importing() { "Importing to MEGA…" } else { "Import to MEGA" };
                list = list
                    .child(phone_row(("phone", index), phone.name.clone(), c.text, c).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _event: &MouseDownEvent, window, cx| {
                            this.open_phone(open.clone(), window, cx);
                        }),
                    ))
                    .child(phone_row(("phone-import", index), import_label.into(), c.accent, c).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _event: &MouseDownEvent, window, cx| {
                            if this.prompt.is_none() {
                                this.import_from(import.clone(), window, cx);
                            }
                        }),
                    ));
            }
        }
        if !self.media.is_empty() {
            list = list.child(section_label("Media", c.dim));
            for (index, place) in self.media.iter().enumerate() {
                list = list.child(self.place_row(
                    ("media", index),
                    place.label.clone(),
                    place.path.clone(),
                    place.space,
                    cx,
                ));
            }
        }
        div()
            .relative()
            .w(self.sidebar_w)
            .h_full()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(rgb(c.panel))
            .child(list)
            .child(self.scrollbar(self.sidebar_scroll.clone(), ScrollBarId::Sidebar, cx))
    }

    /// A thin bar along the right edge of its parent, painted only when the
    /// content overflows. Drag the thumb, or click the track to jump.
    fn scrollbar(
        &self,
        scroll: ScrollHandle,
        which: ScrollBarId,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let entity = cx.entity();
        let dragging = self.scroll_drag.is_some_and(|drag| drag.which == which);
        let thumb_color = self.palette.muted;
        let hot_color = self.palette.text;
        canvas(
            {
                let scroll = scroll.clone();
                move |bounds, window, _cx| {
                    scroll_bar(&scroll, bounds).map(|_| {
                        window.insert_hitbox(bounds, HitboxBehavior::BlockMouseExceptScroll)
                    })
                }
            },
            move |bounds, hitbox, window, _cx| {
                let Some(bar) = scroll_bar(&scroll, bounds) else {
                    return;
                };
                let hovered = hitbox
                    .as_ref()
                    .is_some_and(|hitbox| hitbox.is_hovered(window));
                if let Some(hitbox) = hitbox.as_ref() {
                    window.set_cursor_style(CursorStyle::ResizeUpDown, hitbox);
                }
                let color = if dragging || hovered {
                    hot_color
                } else {
                    thumb_color
                };
                window.paint_quad(fill(bar.thumb_bounds, rgb(color)).corner_radii(px(2.)));
                paint_scroll(bounds, scroll.clone(), entity.clone(), which, window);
            },
        )
        .absolute()
        .top_0()
        .bottom_0()
        .right_0()
        .w(px(8.))
    }

    fn place_row(
        &self,
        id: impl Into<gpui::ElementId>,
        label: String,
        path: PathBuf,
        space: Option<fsops::DiskSpace>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let c = self.palette;
        let active = path == self.cwd;
        let click_path = path.clone();
        let tab_path = path.clone();
        let menu_path = path.clone();
        attach_drop(
            div()
                .id(id)
                .mx(px(8.))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(4.))
                .cursor_pointer()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .bg(rgb(if active { c.select } else { c.panel }))
                .text_color(rgb(if active { c.accent } else { c.text }))
                .hover(|style| style.bg(rgb(c.elevated)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _event: &MouseDownEvent, window, cx| {
                        this.navigate(click_path.clone(), true, None, window, cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _event: &MouseDownEvent, window, cx| {
                        this.open_tab(tab_path.clone(), false, window, cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        this.open_menu(menu_path.clone(), event.position, window, cx);
                        cx.stop_propagation();
                    }),
                ),
            path,
            true,
            c.drop,
            cx,
        )
        .child(match space {
            None => div().child(label),
            Some(space) => place_usage(label, space, c, active),
        })
    }

    /// A line between panes. Drag it to resize; double-click puts the default back.
    fn divider(&self, which: Divider, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        let active = self.divider_drag == Some(which);
        div()
            .id(match which {
                Divider::Sidebar => "divider-sidebar",
                Divider::Preview => "divider-preview",
                Divider::SizeColumn => "divider-size",
                Divider::ModifiedColumn => "divider-modified",
            })
            .flex_shrink_0()
            .w(px(5.))
            .h_full()
            .flex()
            .justify_center()
            .cursor(CursorStyle::ResizeLeftRight)
            .group("divider")
            .child(
                div()
                    .w(px(if active { 3. } else { 1. }))
                    .h_full()
                    .bg(rgb(if active { c.accent } else { c.line }))
                    .group_hover("divider", |style| style.w(px(3.)).bg(rgb(c.accent))),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    if event.click_count >= 2 {
                        match which {
                            Divider::Sidebar => this.sidebar_w = px(SIDEBAR_W),
                            Divider::Preview => this.preview_w = None,
                            Divider::SizeColumn => this.size_col_w = px(SIZE_COL_W),
                            Divider::ModifiedColumn => this.modified_col_w = px(MODIFIED_COL_W),
                        }
                        this.divider_drag = None;
                        this.save_layout();
                    } else {
                        this.divider_drag = Some(which);
                    }
                    cx.notify();
                }),
            )
    }

    /// Covers the window while a divider moves, so the mouse reaches nothing else.
    fn divider_overlay(
        &self,
        which: Divider,
        viewport_w: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("divider-overlay")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .cursor(CursorStyle::ResizeLeftRight)
            .on_mouse_move(
                cx.listener(move |this, event: &MouseMoveEvent, _window, cx| {
                    if !event.dragging() {
                        // The button came up outside the window.
                        this.divider_drag = None;
                        this.save_layout();
                        cx.notify();
                        return;
                    }
                    let x = event.position.x;
                    match which {
                        Divider::Sidebar => {
                            this.sidebar_w = x.clamp(px(SIDEBAR_MIN), px(SIDEBAR_MAX))
                        }
                        Divider::Preview => {
                            let most =
                                (viewport_w - this.sidebar_w - px(LIST_MIN)).max(px(PREVIEW_MIN));
                            this.preview_w = Some((viewport_w - x).clamp(px(PREVIEW_MIN), most));
                        }
                        // The edge follows the mouse: moving left widens.
                        Divider::SizeColumn | Divider::ModifiedColumn => {
                            let (from_x, from_w) = this.column_drag_from;
                            let width = (from_w - (x - from_x)).clamp(px(COL_MIN), px(COL_MAX));
                            if which == Divider::SizeColumn {
                                this.size_col_w = width;
                            } else {
                                this.modified_col_w = width;
                            }
                        }
                    }
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _window, cx| {
                    this.divider_drag = None;
                    this.save_layout();
                    cx.notify();
                }),
            )
    }

    fn read_layout(&mut self) {
        let Ok(text) = std::fs::read_to_string(&self.layout_file) else {
            return;
        };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let Ok(value) = value.trim().parse::<f32>() else {
                continue;
            };
            match key.trim() {
                "sidebar" => self.sidebar_w = px(value.clamp(SIDEBAR_MIN, SIDEBAR_MAX)),
                "preview" => self.preview_w = Some(px(value.max(PREVIEW_MIN))),
                "size_column" => self.size_col_w = px(value.clamp(COL_MIN, COL_MAX)),
                "modified_column" => self.modified_col_w = px(value.clamp(COL_MIN, COL_MAX)),
                _ => {}
            }
        }
    }

    fn save_layout(&mut self) {
        let mut text = format!("sidebar={}\n", f32::from(self.sidebar_w).round());
        text.push_str(&format!(
            "size_column={}\nmodified_column={}\n",
            f32::from(self.size_col_w).round(),
            f32::from(self.modified_col_w).round()
        ));
        if let Some(width) = self.preview_w {
            text.push_str(&format!("preview={}\n", f32::from(width).round()));
        }
        let saved = std::fs::create_dir_all(fsops::config_dir())
            .and_then(|()| std::fs::write(&self.layout_file, text));
        if let Err(err) = saved {
            self.error = Some(format!("Saving layout: {err}"));
        }
    }

    fn render_preview(&self, width: Pixels, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        let pane = div()
            .relative()
            .w(width)
            .flex_shrink_0()
            .h_full()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(rgb(c.panel));
        let Some(state) = self.preview.as_ref() else {
            return pane;
        };
        let info = self
            .listing
            .cursor_info()
            .filter(|info| info.path == state.path);
        let name = info
            .as_ref()
            .map(|info| info.name.to_string())
            .unwrap_or_else(|| state.path.display().to_string());
        let size = info.as_ref().and_then(|info| info.size);
        let mut facts: Vec<String> = Vec::new();
        match &state.data {
            None => facts.push("Reading…".into()),
            Some(Preview::Text { lines, truncated }) => {
                facts.push("Text".into());
                facts.push(format!(
                    "{}{} {}",
                    if *truncated { "first " } else { "" },
                    lines.len(),
                    if lines.len() == 1 { "line" } else { "lines" }
                ));
            }
            Some(Preview::Image | Preview::Photo(_)) => facts.push(
                state
                    .path
                    .extension()
                    .map(|ext| format!("{} image", ext.to_string_lossy().to_uppercase()))
                    .unwrap_or_else(|| "Image".into()),
            ),
            Some(Preview::Folder {
                dirs,
                files,
                hidden,
                ..
            }) => {
                facts.push(format!(
                    "{dirs} {}, {files} {}",
                    if *dirs == 1 { "folder" } else { "folders" },
                    if *files == 1 { "file" } else { "files" },
                ));
                if *hidden > 0 {
                    facts.push(format!("{hidden} hidden"));
                }
            }
            Some(Preview::Video) => {
                facts.push(
                    state
                        .path
                        .extension()
                        .map(|ext| format!("{} movie", ext.to_string_lossy().to_uppercase()))
                        .unwrap_or_else(|| "Movie".into()),
                );
                if let Some((_, view)) = self.pane_player.as_ref().filter(|(have, _)| *have == state.path) {
                    facts.extend(view.read(cx).facts());
                }
            }
            Some(Preview::Binary) => {
                facts.push(openers::mime_type(&state.path).unwrap_or_else(|| "No preview".into()))
            }
            Some(Preview::Error(_)) => facts.push("Cannot read".into()),
        }
        if let Some(size) = size {
            facts.push(format::format_size(size));
        }
        if let Some(modified) = state.modified {
            facts.push(format::format_mtime(modified));
        }
        let header = div()
            .flex_shrink_0()
            .px(px(14.))
            .py(px(8.))
            .border_b_1()
            .border_color(rgb(c.line))
            .child(
                div()
                    .text_color(rgb(c.accent))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(name),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(c.muted))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(facts.join("  ·  ")),
            );
        let body = div()
            .id("preview")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .track_scroll(&self.preview_scroll);
        let body =
            match &state.data {
                None => body,
                Some(Preview::Text { lines, truncated }) => {
                    let digits = lines.len().max(1).to_string().len();
                    let mut text = div()
                        .py(px(8.))
                        .font_family(preview::mono_font())
                        .text_size(px(12.));
                    for (ix, line) in lines.iter().enumerate() {
                        text = text.child(
                            div()
                                .flex()
                                .gap(px(12.))
                                .px(px(10.))
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(rgb(c.dim))
                                        .child(format!("{:>digits$}", ix + 1)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .text_color(rgb(c.text))
                                        .child(if line.is_empty() {
                                            " ".into()
                                        } else {
                                            line.clone()
                                        }),
                                ),
                        );
                    }
                    if lines.is_empty() {
                        text = text
                            .child(div().px(px(10.)).text_color(rgb(c.dim)).child("Empty file"));
                    }
                    if *truncated {
                        text = text.child(
                            div()
                                .px(px(10.))
                                .pt(px(8.))
                                .text_color(rgb(c.dim))
                                .child("… the rest is not shown. Enter opens the file."),
                        );
                    }
                    body.child(text)
                }
                Some(image @ (Preview::Image | Preview::Photo(_))) => body.child(
                    // Its own cache per picture, freed when the next one shows.
                    // GPUI's shared one keeps every picture: 48 MB for a photo.
                    div()
                        .size_full()
                        .p(px(12.))
                        .image_cache(gpui::retain_all(gpui::SharedString::from(format!(
                            "picture-{}-{:?}",
                            state.path.display(),
                            state.modified
                        ))))
                        .child(
                        gpui::img(match image {
                            Preview::Photo(jpeg) => jpeg.clone(),
                            _ => state.local.clone().unwrap_or_else(|| state.path.clone()),
                        })
                            .size_full()
                            .object_fit(gpui::ObjectFit::ScaleDown),
                    ),
                ),
                Some(Preview::Folder { names, .. }) => {
                    let mut list = div().py(px(6.)).text_size(px(13.));
                    for (name, is_dir) in names {
                        list = list.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .px(px(14.))
                                .py(px(2.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_color(rgb(if *is_dir { c.accent } else { c.text }))
                                .child(kind_dot(
                                    if *is_dir { Kind::Dir } else { Kind::File },
                                    false,
                                    c,
                                ))
                                .child(name.clone()),
                        );
                    }
                    if names.is_empty() {
                        list = list.child(
                            div()
                                .px(px(14.))
                                .text_color(rgb(c.dim))
                                .child("Empty folder"),
                        );
                    }
                    body.child(list)
                }
                Some(Preview::Video) => {
                    match self.pane_player.as_ref().filter(|(have, _)| *have == state.path) {
                        Some((_, view)) => body.child(div().size_full().child(view.clone())),
                        None => body.child(div().p(px(14.)).text_color(rgb(c.dim)).child(
                            if crypt::is_encrypted_movie(&state.path) {
                                "An encrypted movie. Enter plays it with your password, without decrypting it to disk. Shift-P plays it here."
                            } else if cloud::is_remote(&state.path) {
                                "Enter plays this movie from MEGA without downloading it first. Shift-P plays it here."
                            } else {
                                "Enter plays this movie."
                            },
                        )),
                    }
                }
                Some(Preview::Binary) => body.child(div().p(px(14.)).text_color(rgb(c.dim)).child(
                    "No preview for this kind of file. Enter opens it, i shows properties.",
                )),
                Some(Preview::Error(err)) => body.child(
                    div()
                        .p(px(14.))
                        .text_color(rgb(c.danger))
                        .child(err.clone()),
                ),
            };
        pane.child(header).child(
            div()
                .relative()
                .flex_1()
                .min_h(px(0.))
                .flex()
                .flex_col()
                .child(body)
                .child(self.scrollbar(self.preview_scroll.clone(), ScrollBarId::Preview, cx)),
        )
    }

    fn render_main(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .key_context("BeeFile")
            .track_focus(&self.focus)
            .child(self.render_header(cx))
            .child(if self.help {
                self.render_help(cx)
            } else if self.tasks_on {
                self.render_tasks(cx)
            } else {
                self.render_rows(cx)
            })
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        div()
            .w_full()
            .flex()
            .items_center()
            .h(px(ROW_H))
            .px(px(8.))
            .gap(px(8.))
            .text_size(px(12.))
            .text_color(rgb(c.muted))
            .border_b_1()
            .border_color(rgb(c.line))
            .child(div().w(px(18.)).flex_shrink_0())
            .child(div().w(px(14.)).flex_shrink_0())
            .child(self.header_cell("Name", SortKey::Name, true, cx))
            .child(self.column_edge(Divider::SizeColumn, cx))
            .child(self.header_cell("Size", SortKey::Size, false, cx))
            .child(self.column_edge(Divider::ModifiedColumn, cx))
            .child(self.header_cell("Modified", SortKey::Modified, false, cx))
    }

    /// A grip between two column titles. It takes no room (the negative
    /// margin cancels the extra gap), so the titles stay above their rows.
    /// Drag to resize the column to its right; double-click resets it.
    fn column_edge(&self, which: Divider, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        let active = self.divider_drag == Some(which);
        let group = match which {
            Divider::SizeColumn => "edge-size",
            _ => "edge-modified",
        };
        div()
            .relative()
            .w(px(0.))
            .mx(px(-4.))
            .h(px(ROW_H))
            .flex_shrink_0()
            .child(
                div()
                    .id(group)
                    .group(group)
                    .absolute()
                    .top_0()
                    .left(px(-5.))
                    .w(px(10.))
                    .h(px(ROW_H))
                    .flex()
                    .justify_center()
                    .cursor(CursorStyle::ResizeLeftRight)
                    .child(
                        div()
                            .w(px(if active { 2. } else { 1. }))
                            .h(px(ROW_H - 12.))
                            .mt(px(6.))
                            .bg(rgb(if active { c.accent } else { c.line }))
                            .group_hover(group, |style| style.w(px(2.)).bg(rgb(c.accent))),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                            cx.stop_propagation();
                            let width = if which == Divider::SizeColumn {
                                this.size_col_w
                            } else {
                                this.modified_col_w
                            };
                            if event.click_count >= 2 {
                                match which {
                                    Divider::SizeColumn => this.size_col_w = px(SIZE_COL_W),
                                    _ => this.modified_col_w = px(MODIFIED_COL_W),
                                }
                                this.divider_drag = None;
                                this.save_layout();
                            } else {
                                this.column_drag_from = (event.position.x, width);
                                this.divider_drag = Some(which);
                            }
                            cx.notify();
                        }),
                    ),
            )
    }

    fn header_cell(
        &self,
        title: &'static str,
        key: SortKey,
        grow: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let label = format!("{title}{}", self.sort_arrow(key));
        let mut cell = div()
            .id(title)
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _event: &MouseDownEvent, _window, cx| {
                    if this.typing() {
                        return;
                    }
                    this.listing.set_sort(key);
                    this.reveal(cx);
                }),
            )
            .child(label);
        cell = cell.overflow_hidden().whitespace_nowrap();
        if grow {
            cell = cell.flex_1().min_w(px(0.));
        } else if key == SortKey::Size {
            cell = cell.w(self.size_col_w).flex_shrink_0().flex().justify_end();
        } else {
            cell = cell.w(self.modified_col_w).flex_shrink_0();
        }
        cell
    }

    fn render_rows(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        if self.listing.is_empty() {
            let message = if self.listing.query.is_empty() {
                "Empty directory"
            } else {
                "Nothing matches"
            };
            let cwd = self.cwd.clone();
            let c = self.palette;
            return attach_drop(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(rgb(c.muted)),
                cwd.clone(),
                false,
                c.drop,
                cx,
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.open_menu(cwd.clone(), event.position, window, cx);
                }),
            )
            .child(message);
        }
        let count = self.listing.len();
        let cwd = self.cwd.clone();
        let cwd_menu = cwd.clone();
        let list_drop = self.palette.drop;
        let list_scroll = self.scroll.0.borrow().base_handle.clone();
        let scrollbar = self.scrollbar(list_scroll, ScrollBarId::List, cx);
        let usage_max = if self.usage_on { self.usage_max() } else { 0 };
        div()
            .relative()
            .flex_1()
            .min_h(px(0.))
            .child(
                attach_drop(
                    uniform_list(
                        "rows",
                        count,
                        cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                            let mut items = Vec::new();
                            let (size_col_w, modified_col_w) = (this.size_col_w, this.modified_col_w);
                            for ix in range {
                                let Some(info) = this.listing.info(ix) else {
                                    continue;
                                };
                                let name = info.name.to_string();
                                let kind = info.kind;
                                let is_parent = info.is_parent;
                                let size = info.size;
                                let modified = info.modified;
                                let path = info.path.to_path_buf();
                                let marked = this.marks.contains(&path);
                                let selected = ix == this.listing.cursor;
                                let c = this.palette;
                                let name_color = if is_parent {
                                    c.dim
                                } else {
                                    match kind {
                                        Kind::Dir => c.accent,
                                        Kind::Symlink => c.link,
                                        Kind::File => c.text,
                                        Kind::Other => c.muted,
                                    }
                                };
                                let measuring = this.usage_on
                                    && kind == Kind::Dir
                                    && size.is_none()
                                    && this.usage_pending.contains(&path);
                                let size_text = if measuring {
                                    "…".into()
                                } else if is_parent || size.is_none() {
                                    "-".into()
                                } else {
                                    format::format_size(size.unwrap_or(0))
                                };
                                // Disk usage: tint by share of the largest row.
                                let heat = match size {
                                    Some(bytes) if usage_max > 0 && !is_parent => {
                                        Some(usage::heat_color(usage::heat(bytes, usage_max)))
                                    }
                                    _ => None,
                                };
                                let row_bg = match heat {
                                    Some(color) if !selected => usage::mix(c.bg, color, 0.26),
                                    _ if selected => c.select,
                                    _ => c.bg,
                                };
                                let hover_bg = match heat {
                                    Some(color) => usage::mix(c.elevated, color, 0.34),
                                    None => c.elevated,
                                };
                                let size_color = heat.unwrap_or(c.muted);
                                let time_text = modified
                                    .map(format::format_mtime)
                                    .unwrap_or_else(|| "-".into());
                                let drop_here = is_parent
                                    || kind == Kind::Dir
                                    || (kind == Kind::Symlink && path.is_dir());
                                let menu_path = path.clone();
                                let tab_path = path.clone();
                                let mut row = div()
                                    .id(("row", ix))
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .h(px(ROW_H))
                                    .px(px(8.))
                                    .gap(px(8.))
                                    .bg(rgb(row_bg))
                                    .cursor_pointer()
                                    .hover(move |style| {
                                        if selected {
                                            style
                                        } else {
                                            style.bg(rgb(hover_bg))
                                        }
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(
                                            move |this, event: &MouseDownEvent, window, cx| {
                                                this.on_row_click(ix, event, window, cx);
                                            },
                                        ),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Middle,
                                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                            if drop_here {
                                                this.open_tab(tab_path.clone(), false, window, cx);
                                            }
                                        }),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(
                                            move |this, event: &MouseDownEvent, window, cx| {
                                                cx.stop_propagation();
                                                this.listing.move_to(ix);
                                                this.focus.focus(window);
                                                this.open_menu(
                                                    menu_path.clone(),
                                                    event.position,
                                                    window,
                                                    cx,
                                                );
                                            },
                                        ),
                                    );
                                if !is_parent && this.prompt.is_none() {
                                    let dragged = FileDrag {
                                        paths: this.drag_paths_for(&path),
                                    };
                                    let ghost = c;
                                    row =
                                        row.on_drag(dragged, move |drag, _offset, _window, cx| {
                                            let label = drag_label(&drag.paths);
                                            cx.new(move |_| DragGhost {
                                                label,
                                                colors: ghost,
                                            })
                                        });
                                }
                                row = if drop_here {
                                    attach_drop(row, path.clone(), true, c.drop, cx)
                                } else {
                                    attach_drop(row, this.cwd.clone(), false, c.drop, cx)
                                };
                                items.push(
                                    row.child(
                                        div()
                                            .w(px(18.))
                                            .flex_shrink_0()
                                            .flex()
                                            .justify_center()
                                            .child(dot(c.accent, marked)),
                                    )
                                    .child(
                                        div()
                                            .w(px(14.))
                                            .flex_shrink_0()
                                            .flex()
                                            .justify_center()
                                            .child(kind_dot(kind, is_parent, c)),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_color(rgb(name_color))
                                            .child(name),
                                    )
                                    .child(
                                        div()
                                            .w(size_col_w)
                                            .flex_shrink_0()
                                            .flex()
                                            .justify_end()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_color(rgb(size_color))
                                            .child(size_text),
                                    )
                                    .child(
                                        div()
                                            .w(modified_col_w)
                                            .flex_shrink_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_color(rgb(c.muted))
                                            .child(time_text),
                                    ),
                                );
                            }
                            items
                        }),
                    )
                    .track_scroll(self.scroll.clone())
                    .size_full(),
                    cwd,
                    false,
                    list_drop,
                    cx,
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        this.open_menu(cwd_menu.clone(), event.position, window, cx);
                    }),
                ),
            )
            .child(scrollbar)
    }

    fn render_help(&self, cx: &mut Context<Self>) -> gpui::Div {
        let c = self.palette;
        // Block with a scrollport, like the sidebar: a column would squeeze
        // the lines together when the window is short.
        let mut list = div()
            .id("help")
            .size_full()
            .px(px(20.))
            .py(px(12.))
            .overflow_y_scroll()
            .track_scroll(&self.help_scroll)
            .child(
                div()
                    .text_color(rgb(c.accent))
                    .pb(px(6.))
                    .child(format!("BeeFile {}", crate::version::label())),
            );
        for (keys, action) in HELP {
            list = list.child(
                div()
                    .flex()
                    .py(px(2.))
                    .gap(px(16.))
                    .child(div().w(px(220.)).text_color(rgb(c.text)).child(*keys))
                    .child(div().text_color(rgb(c.muted)).child(*action)),
            );
        }
        list = list.child(
            div()
                .pt(px(10.))
                .text_color(rgb(c.dim))
                .child("j  k  PgUp  PgDn or the wheel scroll this page.  ?  or Esc closes it."),
        );
        div()
            .relative()
            .flex_1()
            .min_h(px(0.))
            .child(list)
            .child(self.scrollbar(self.help_scroll.clone(), ScrollBarId::Help, cx))
    }

    /// The progress shown for a task: its own, or the running transfer.
    fn task_progress(&self, task: &Task) -> Option<Arc<cloud::Progress>> {
        task.follows_transfer().then(|| self.active_progress()).flatten()
    }

    /// The Tasks page: what BeeFile is doing, here and in its MCP server,
    /// with a Stop for what can be stopped and what ended lately.
    fn render_tasks(&self, cx: &mut Context<Self>) -> gpui::Div {
        let c = self.palette;
        let local = tasks::list();
        let running = self.running_tasks();
        let finished = local.iter().filter(|task| !task.is_running()).count();
        let mut list = div()
            .id("tasks")
            .size_full()
            .px(px(20.))
            .py(px(12.))
            .overflow_y_scroll()
            .track_scroll(&self.help_scroll)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .pb(px(8.))
                    .child(div().text_color(rgb(c.accent)).child(match running {
                        0 => "Tasks — nothing running".to_string(),
                        1 => "Tasks — 1 running".to_string(),
                        n => format!("Tasks — {n} running"),
                    }))
                    .when(finished > 0, |row| {
                        row.child(
                            task_button("tasks-clear", "Clear finished", c.muted, c).on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|_this, _event: &MouseDownEvent, _window, cx| {
                                    tasks::clear_finished();
                                    cx.notify();
                                }),
                            ),
                        )
                    }),
            );
        // MEGA's connection is work too, though no task of its own.
        let mega_step = match self.mega.status() {
            cloud::Status::Connecting => Some("Connecting to MEGA"),
            cloud::Status::Loading => Some("Reading the MEGA file tree"),
            _ => None,
        };
        if let Some(step) = mega_step {
            list = list.child(task_card(c, step.to_string(), String::new(), "running".into(), c.accent, None, None));
        }
        for task in &local {
            let (state, color, detail) = match task.end() {
                None if task.is_stopping() => ("stopping".to_string(), c.danger, task.detail()),
                None => {
                    let progress = self.task_progress(task);
                    let mut detail = progress.as_ref().map(|p| p.text()).unwrap_or_default();
                    let own = task.detail();
                    if !own.is_empty() {
                        detail = if detail.is_empty() { own } else { format!("{detail}  ·  {own}") };
                    }
                    (format!("running {}", tasks::format_elapsed(task.elapsed())), c.accent, detail)
                }
                Some((tasks::End::Done(message), _)) => {
                    (format!("done in {}", tasks::format_elapsed(task.elapsed())), c.ok, message)
                }
                Some((tasks::End::Failed(err), _)) => ("failed".to_string(), c.danger, err),
                Some((tasks::End::Cancelled, _)) => {
                    ("stopped".to_string(), c.muted, "Stopped. What was done before stays.".to_string())
                }
            };
            let fraction = task
                .is_running()
                .then(|| self.task_progress(task).and_then(|p| p.fraction()))
                .flatten();
            let stop = task.can_stop().then(|| {
                let target = Arc::clone(task);
                task_button(("task-stop", task.id as usize), "Stop", c.danger, c).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _event: &MouseDownEvent, _window, cx| {
                        target.stop();
                        if this.busy_task.as_ref().is_some_and(|busy| Arc::ptr_eq(busy, &target)) {
                            this.can_cancel = false;
                            this.note = Some("Cancelling…".into());
                            this.error = None;
                        }
                        this.sync_usage_task();
                        cx.notify();
                    }),
                )
            });
            list = list.child(task_card(c, task.title.clone(), detail, state, color, fraction, stop));
        }
        let now = tasks::unix_now();
        for (ix, job) in self.remote_tasks.iter().enumerate() {
            let took = job.ended.unwrap_or(now).saturating_sub(job.started);
            let took = tasks::format_elapsed(Duration::from_secs(took));
            let (state, color) = match job.state.as_str() {
                "running" => (format!("running {took}"), c.accent),
                "cancelling" => ("stopping".to_string(), c.danger),
                "done" => (format!("done in {took}"), c.ok),
                "failed" => ("failed".to_string(), c.danger),
                other => (other.to_string(), c.muted),
            };
            let stop = (job.state == "running").then(|| {
                let (pid, id) = (job.pid, job.id.clone());
                task_button(("remote-stop", ix), "Stop", c.danger, c).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _event: &MouseDownEvent, _window, cx| {
                        match tasks::request_remote_cancel(pid, &id) {
                            Ok(()) => {
                                this.note = Some(if id == phone::JOB {
                                    "Stopping the import. What is uploaded stays".into()
                                } else {
                                    "Asked the MCP job to stop. The file in progress finishes first.".into()
                                });
                                this.error = None;
                            }
                            Err(err) => this.error = Some(err),
                        }
                        cx.notify();
                    }),
                )
            });
            let fraction = job.is_running().then_some(job.fraction).flatten();
            list = list.child(task_card(c, job.title.clone(), job.detail.clone(), state, color, fraction, stop));
        }
        if local.is_empty() && self.remote_tasks.is_empty() && mega_step.is_none() {
            list = list.child(
                div()
                    .py(px(12.))
                    .text_color(rgb(c.muted))
                    .child("BeeFile is not doing anything in the background. Copies, moves, uploads, downloads, encryption and folder sizing show up here, and jobs an AI agent started through BeeFile's MCP server."),
            );
        }
        list = list.child(
            div()
                .pt(px(10.))
                .text_color(rgb(c.dim))
                .child("One copy, move or transfer runs at a time.  Shift-T or Esc closes this page."),
        );
        div()
            .relative()
            .flex_1()
            .min_h(px(0.))
            .child(list)
            .child(self.scrollbar(self.help_scroll.clone(), ScrollBarId::Help, cx))
    }

    fn render_prompt(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        if let Some(prompt) = &self.prompt {
            let message = prompt_message(prompt);
            let danger = matches!(prompt.kind, PromptKind::Delete { .. });
            div()
                .key_context("Prompt")
                .track_focus(&self.prompt_focus)
                .on_key_down(cx.listener(Self::handle_prompt_key))
                .flex()
                .items_center()
                .gap(px(10.))
                .h(px(36.))
                .px(px(12.))
                .bg(rgb(c.elevated))
                .border_t_1()
                .border_color(rgb(if danger { c.danger } else { c.accent }))
                .child(
                    div()
                        .text_color(rgb(if danger { c.danger } else { c.accent }))
                        .child(prompt.kind.label()),
                )
                .child(
                    div()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(message),
                )
        } else {
            let hint = if self.listing.query.is_empty() {
                "Press  /  to filter     ?  help".to_string()
            } else {
                format!("Filter: {}     esc clears", self.listing.query)
            };
            div()
                .flex()
                .items_center()
                .h(px(28.))
                .px(px(12.))
                .text_size(px(12.))
                .text_color(rgb(c.dim))
                .bg(rgb(c.panel))
                .border_t_1()
                .border_color(rgb(c.line))
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _event: &MouseDownEvent, window, cx| {
                        let text = this.listing.query.clone();
                        let cursor = text.len();
                        this.open_prompt(PromptKind::Filter, text, cursor, window, cx);
                    }),
                )
                .child(hint)
        }
    }

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let visible = self
            .listing
            .rows
            .iter()
            .filter(|row| matches!(row, model::Row::Item(_)))
            .count();
        let mut parts = vec![format!("{visible} items")];
        if !self.listing.show_hidden {
            let hidden = self.listing.hidden_count();
            if hidden > 0 {
                parts.push(format!("{hidden} hidden"));
            }
        }
        if !self.marks.is_empty() {
            parts.push(format!("{} marked", self.marks.len()));
        }
        if self.usage_on {
            if self.usage_pending.is_empty() {
                let total: u64 = self
                    .listing
                    .entries
                    .iter()
                    .filter_map(|entry| entry.size)
                    .sum();
                let hidden: u64 = self
                    .listing
                    .entries
                    .iter()
                    .filter(|entry| model::is_hidden_name(&entry.name))
                    .filter_map(|entry| entry.size)
                    .sum();
                if hidden > 0 && !self.listing.show_hidden {
                    // The total counts hidden items, so say how much of it is out of view.
                    parts.push(format!(
                        "{} here, {} hidden",
                        format::format_size(total),
                        format::format_size(hidden)
                    ));
                } else {
                    parts.push(format!("{} here", format::format_size(total)));
                }
            } else {
                parts.push(format!("sizing {} folders…", self.usage_pending.len()));
            }
        }
        if let Some(free) = self.free {
            parts.push(format!("{} free", format::format_size(free)));
        }
        parts.push(format!(
            "sort {}",
            if self.listing.ascending {
                self.listing.sort.label()
            } else {
                match self.listing.sort {
                    SortKey::Name => "name desc",
                    SortKey::Size => "size desc",
                    SortKey::Modified => "modified desc",
                }
            }
        ));
        if let Some(clip) = &self.clipboard {
            let (word, count) = match clip {
                Clip::Copy(paths) => ("copy", paths.len()),
                Clip::Cut(paths) => ("cut", paths.len()),
            };
            parts.push(format!("{word} {count}"));
        }
        if self.busy {
            parts.push("busy".into());
        }
        let left = if let Some(info) = self.listing.cursor_info() {
            match &info.kind {
                Kind::Symlink => {
                    let target = self
                        .listing
                        .entries
                        .iter()
                        .find(|entry| entry.path == info.path)
                        .and_then(|entry| entry.link_target.as_ref())
                        .map(|target| target.display().to_string())
                        .unwrap_or_else(|| "link".into());
                    format!("{} → {target}", info.name)
                }
                _ => info.name.to_string(),
            }
        } else {
            String::new()
        };
        let c = self.palette;
        let theme_label = self.theme_label.clone();
        let running = self.running_tasks();
        let bar = if self.busy {
            self.active_progress().and_then(|progress| progress.fraction())
        } else {
            None
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .h(px(28.))
            .px(px(12.))
            .bg(rgb(c.panel))
            .border_t_1()
            .border_color(rgb(c.line))
            .text_size(px(12.))
            .overflow_hidden()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(rgb(if self.error.is_some() {
                        c.danger
                    } else {
                        c.text
                    }))
                    .child(
                        self.error
                            .clone()
                            .or_else(|| self.note.clone())
                            .unwrap_or(left),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .flex_shrink_0()
                    .when_some(bar, |row, fraction| row.child(progress_bar(fraction, c)))
                    .child(
                        div()
                            .id("tasks-badge")
                            .px(px(6.))
                            .rounded(px(4.))
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .text_color(rgb(if running > 0 { c.accent } else { c.dim }))
                            .when(self.tasks_on, |badge| badge.bg(rgb(c.line)))
                            .hover(|badge| badge.bg(rgb(c.line)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _event: &MouseDownEvent, _window, cx| {
                                    this.open_tasks(!this.tasks_on, cx);
                                }),
                            )
                            .child(match running {
                                0 => "no tasks".to_string(),
                                1 => "1 task".to_string(),
                                n => format!("{n} tasks"),
                            }),
                    )
                    .child(
                        div()
                            .text_color(rgb(if self.note.as_deref() == Some("Reading…") {
                                c.accent
                            } else if self
                                .clipboard
                                .as_ref()
                                .is_some_and(|clip| matches!(clip, Clip::Cut(_)))
                            {
                                c.ok
                            } else {
                                c.muted
                            }))
                            .whitespace_nowrap()
                            .child(parts.join("   ")),
                    )
                    .child(
                        div()
                            .text_color(rgb(c.dim))
                            .whitespace_nowrap()
                            .child(theme_label),
                    )
                    .child(
                        div()
                            .text_color(rgb(c.dim))
                            .whitespace_nowrap()
                            .child(crate::version::label()),
                    ),
            )
    }

    fn menu_layer(&self, menu: ContextMenu, cx: &mut Context<Self>) -> impl IntoElement {
        let path = menu.path.clone();
        let is_dir = path.is_dir();
        let is_file = path.is_file();
        let favorite = self.favorites.iter().any(|have| have == &path);
        let favorite_label = if favorite {
            "Remove from favorites".to_string()
        } else {
            "Add to favorites".to_string()
        };
        let title = format::display_path(&path, &self.home);
        let c = self.palette;
        let remote = cloud::is_remote(&path);
        let mut panel = div()
            .id("context-menu")
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.menu = None;
                cx.notify();
            }))
            .w(px(280.))
            .py(px(4.))
            .bg(rgb(c.elevated))
            .border_1()
            .border_color(rgb(c.line))
            .rounded(px(6.))
            .text_size(px(13.))
            .child(
                div()
                    .px(px(12.))
                    .pt(px(6.))
                    .pb(px(4.))
                    .text_size(px(12.))
                    .text_color(rgb(c.muted))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(title),
            );
        if remote {
            return anchored()
                .position(menu.position)
                .snap_to_window_with_margin(px(8.))
                .child(self.mega_menu(panel, &path, cx));
        }
        if is_file {
            panel = self.file_menu(panel, &menu, cx);
        } else if is_dir {
            let tab_path = path.clone();
            let foot_path = path.clone();
            let cursor_path = path.clone();
            panel = panel
                .child(menu_action(
                    "context-menu-tab",
                    "Open in new tab  ·  Ctrl-Enter".to_string(),
                    c.select,
                    cx,
                    move |this, window, cx| this.open_tab(tab_path.clone(), true, window, cx),
                ))
                .child(menu_action(
                    "context-menu-foot",
                    "Open foot here".to_string(),
                    c.select,
                    cx,
                    move |this, _window, cx| this.open_here(fsops::HereApp::Foot, &foot_path, cx),
                ))
                .child(menu_action(
                    "context-menu-cursor",
                    "Open Cursor here".to_string(),
                    c.select,
                    cx,
                    move |this, _window, cx| {
                        this.open_here(fsops::HereApp::Cursor, &cursor_path, cx);
                    },
                ));
        }
        if is_dir || favorite {
            if is_dir || is_file {
                panel = panel.child(menu_rule(c.line));
            }
            let fav_path = path.clone();
            panel = panel.child(menu_action(
                "context-menu-favorite",
                favorite_label,
                c.select,
                cx,
                move |this, _window, cx| this.toggle_favorite(&fav_path, cx),
            ));
        }
        let hidden_label = if self.listing.show_hidden {
            "Hide hidden files"
        } else {
            "Show hidden files"
        };
        if self.in_cwd(&menu.listed) {
            panel = self.new_items(panel.child(menu_rule(c.line)), cx);
        }
        panel = panel.child(menu_rule(c.line)).child(menu_action(
            "context-menu-hidden",
            format!("{hidden_label}  ·  Ctrl-H"),
            c.select,
            cx,
            move |this, _window, cx| this.flip_hidden(cx),
        ));
        if is_dir || is_file {
            let copy_path = menu.listed.clone();
            let props_path = menu.listed.clone();
            panel = panel
                .child(menu_rule(c.line))
                .child(menu_action(
                    "context-menu-copy-path",
                    "Copy path  ·  Y".to_string(),
                    c.select,
                    cx,
                    move |this, _window, cx| this.copy_path_of(&copy_path, cx),
                ))
                .child(menu_action(
                    "context-menu-properties",
                    "Properties  ·  i".to_string(),
                    c.select,
                    cx,
                    move |this, window, cx| this.open_properties(props_path.clone(), window, cx),
                ));
        }
        anchored()
            .position(menu.position)
            .snap_to_window_with_margin(px(8.))
            .child(panel)
    }

    /// A centered card over a dimmed window. Esc, Enter, `i`, a click
    /// outside, or Close dismisses it.
    fn properties_layer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        let dialog = self.properties.as_ref().expect("properties open");
        let p = &dialog.props;
        let mut rows: Vec<(&'static str, String)> = vec![
            ("Name", p.name.clone()),
            ("Location", p.location.clone()),
            ("Kind", p.kind.clone()),
        ];
        if let Some(target) = &p.link_target {
            rows.push(("Target", target.clone()));
        }
        if let Some(mime) = &p.mime {
            rows.push(("Type", mime.clone()));
        }
        if p.is_dir {
            let text = match &dialog.usage {
                Some(usage) => props::usage_text(usage),
                None => "Counting…".to_string(),
            };
            rows.push(("Contents", text));
        } else if let Some(size) = p.size {
            rows.push(("Size", props::size_text(size)));
        }
        rows.push(("Permissions", p.mode.clone()));
        rows.push(("Owner", p.owner.clone()));
        rows.push(("Group", p.group.clone()));
        rows.push(("Modified", p.modified.clone()));
        rows.push(("Accessed", p.accessed.clone()));
        rows.push(("Created", p.created.clone()));
        rows.push(("Inode", format!("{}  ·  {} links", p.inode, p.links)));
        if let Some(free) = p.free {
            rows.push(("Free space", format::format_size(free)));
        }
        let mut table = div().flex().flex_col().gap(px(6.)).px(px(18.)).py(px(12.));
        for (label, value) in rows {
            table = table.child(
                div()
                    .flex()
                    .gap(px(14.))
                    .child(
                        div()
                            .w(px(96.))
                            .flex_none()
                            .text_color(rgb(c.muted))
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_color(rgb(c.text))
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(value),
                    ),
            );
        }
        let card = div()
            .id("properties")
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                this.close_properties(window, cx);
            }))
            .w(px(480.))
            .max_w_full()
            .bg(rgb(c.elevated))
            .border_1()
            .border_color(rgb(c.line))
            .rounded(px(8.))
            .text_size(px(13.))
            .child(
                div()
                    .px(px(18.))
                    .pt(px(14.))
                    .pb(px(10.))
                    .border_b_1()
                    .border_color(rgb(c.line))
                    .text_size(px(14.))
                    .text_color(rgb(c.accent))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(format!("Properties  ·  {}", p.name)),
            )
            .child(table)
            .child(
                div().flex().justify_end().px(px(12.)).pb(px(10.)).child(
                    div()
                        .id("properties-close")
                        .px(px(14.))
                        .py(px(5.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(rgb(c.line))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgb(c.select)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, window, cx| {
                                this.close_properties(window, cx);
                                cx.stop_propagation();
                            }),
                        )
                        .child("Close"),
                ),
            );
        div()
            .id("properties-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(px(16.))
            .bg(rgba(0x0000_0066))
            .key_context("Properties")
            .track_focus(&self.props_focus)
            .child(card)
    }

    fn file_menu(
        &self,
        mut panel: gpui::Stateful<gpui::Div>,
        menu: &ContextMenu,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = self.palette;
        if menu.text {
            let note_path = menu.path.clone();
            panel = panel
                .child(menu_action(
                    "context-menu-beenote",
                    "Open with BeeNote".to_string(),
                    colors.select,
                    cx,
                    move |this, _window, cx| this.open_with_beenote(&note_path, cx),
                ))
                .child(menu_rule(colors.line));
        }
        let Some(ext) = menu.ext.clone() else {
            let open_path = menu.path.clone();
            return panel.child(menu_action(
                "context-menu-open",
                "Open".to_string(),
                colors.select,
                cx,
                move |this, _window, cx| this.open_file(&open_path, cx),
            ));
        };
        let linked = self.openers.get(&ext).cloned();
        if let Some(spec) = linked.clone() {
            if !menu.apps.iter().any(|app| app.id == spec) {
                let open_path = menu.path.clone();
                let open_ext = ext.clone();
                let open_spec = spec.clone();
                let display = spec.clone();
                panel = panel.child(menu_action(
                    "context-menu-linked",
                    format!("{spec}  ·  linked"),
                    colors.select,
                    cx,
                    move |this, _window, cx| {
                        this.use_opener(
                            open_ext.clone(),
                            open_spec.clone(),
                            display.clone(),
                            open_path.clone(),
                            true,
                            cx,
                        );
                    },
                ));
            }
        }
        for (index, app) in menu.apps.iter().cloned().enumerate() {
            let marked = linked.as_deref() == Some(app.id.as_str());
            let name = app_label(&app, &menu.apps);
            let label = if marked {
                format!("{name}  ·  linked")
            } else {
                name.clone()
            };
            let open_path = menu.path.clone();
            let open_ext = ext.clone();
            let spec = app.id.clone();
            panel = panel.child(menu_action(
                ("opener", index),
                label,
                colors.select,
                cx,
                move |this, _window, cx| {
                    this.use_opener(
                        open_ext.clone(),
                        spec.clone(),
                        name.clone(),
                        open_path.clone(),
                        marked,
                        cx,
                    );
                },
            ));
        }
        panel = panel.child(menu_rule(colors.line));
        let prompt_path = menu.path.clone();
        let prompt_ext = ext.clone();
        let prefill = linked
            .clone()
            .filter(|spec| !openers::is_desktop_id(spec))
            .unwrap_or_default();
        panel = panel.child(menu_action(
            "context-menu-other",
            "Other command…".to_string(),
            colors.select,
            cx,
            move |this, window, cx| {
                this.prompt_opener(
                    prompt_path.clone(),
                    prompt_ext.clone(),
                    prefill.clone(),
                    window,
                    cx,
                );
            },
        ));
        if linked.is_some() {
            let clear_ext = ext;
            panel = panel.child(menu_action(
                "context-menu-clear",
                "Clear link".to_string(),
                colors.select,
                cx,
                move |this, _window, cx| this.unlink_extension(&clear_ext, cx),
            ));
        }
        panel
    }
}

#[derive(Clone)]
struct ContextMenu {
    path: PathBuf,
    position: Point<Pixels>,
    ext: Option<String>,
    apps: Vec<openers::AppChoice>,
    /// The path is a text file, so the menu offers BeeNote.
    text: bool,
    /// The path as it was clicked, before links were resolved. Properties
    /// describes this one, so a symlink shows as a link.
    listed: PathBuf,
}

struct PropsDialog {
    props: props::Properties,
    /// Folder totals. `None` while the walk runs.
    usage: Option<props::Usage>,
}

fn app_label(app: &openers::AppChoice, apps: &[openers::AppChoice]) -> String {
    let duplicated = apps.iter().filter(|other| other.name == app.name).count() > 1;
    if duplicated {
        let id = app.id.trim_end_matches(".desktop");
        format!("{} ({id})", app.name)
    } else {
        app.name.clone()
    }
}

fn menu_action(
    id: impl Into<gpui::ElementId>,
    label: String,
    select: u32,
    cx: &mut Context<Browser>,
    on_press: impl Fn(&mut Browser, &mut Window, &mut Context<Browser>) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .px(px(12.))
        .py(px(6.))
        .mx(px(4.))
        .rounded(px(4.))
        .cursor_pointer()
        .hover(move |style| style.bg(rgb(select)))
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                on_press(this, window, cx);
                cx.stop_propagation();
            }),
        )
        .child(label)
}

fn menu_rule(line: u32) -> gpui::Div {
    div().my(px(4.)).mx(px(8.)).h(px(1.)).bg(rgb(line))
}

fn folder_label(path: &Path, home: &Path) -> String {
    if path == Path::new("/") {
        return "/".into();
    }
    if path == home {
        return "Home".into();
    }
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

struct FileDrag {
    paths: Vec<PathBuf>,
}

struct DragGhost {
    label: String,
    colors: Palette,
}

impl Render for DragGhost {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let copy = window.modifiers().control;
        let verb = match (copy, window.modifiers().alt) {
            (true, true) => "Encrypt a copy of",
            (false, true) => "Encrypt and move",
            (true, false) => "Copy",
            (false, false) => "Move",
        };
        let colors = self.colors;
        let border = if copy { colors.link } else { colors.accent };
        let mut ghost = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(10.))
            .py(px(6.))
            .bg(rgb(colors.elevated))
            .border_1()
            .border_color(rgb(border))
            .rounded(px(4.))
            .text_size(px(13.))
            .text_color(rgb(colors.text));
        if copy {
            ghost = ghost
                .child(
                    div()
                        .size(px(16.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(rgb(border))
                        .text_color(rgb(colors.bg))
                        .font_weight(gpui::FontWeight::BOLD)
                        .child("+"),
                )
                .child(
                    canvas(
                        |_, _, _| {},
                        |_, _, window, _| window.set_window_cursor_style(CursorStyle::DragCopy),
                    )
                    .size_0(),
                );
        }
        ghost.child(format!("{verb} {}", self.label))
    }
}

/// A small text button on the Tasks page.
fn task_button(id: impl Into<gpui::ElementId>, label: &'static str, color: u32, c: Palette) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px(px(8.))
        .py(px(1.))
        .rounded(px(4.))
        .border_1()
        .border_color(rgb(c.line))
        .text_size(px(12.))
        .text_color(rgb(color))
        .cursor_pointer()
        .hover(|button| button.bg(rgb(c.line)))
        .child(label)
}

/// One task on the Tasks page: title and state, what it is at, its bar.
fn task_card(
    c: Palette,
    title: String,
    detail: String,
    state: String,
    state_color: u32,
    fraction: Option<f32>,
    stop: Option<gpui::Stateful<gpui::Div>>,
) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .my(px(4.))
        .px(px(12.))
        .py(px(8.))
        .rounded(px(6.))
        .bg(rgb(c.panel))
        .border_1()
        .border_color(rgb(c.line))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_color(rgb(c.text))
                        .child(title),
                )
                .child(div().flex_shrink_0().whitespace_nowrap().text_size(px(12.)).text_color(rgb(state_color)).child(state))
                .when_some(stop, |row, stop| row.child(stop)),
        )
        .when(!detail.is_empty(), |card| {
            card.child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(c.muted))
                    .overflow_hidden()
                    .child(detail),
            )
        })
        .when_some(fraction, |card, fraction| card.child(progress_bar(fraction, c)))
}

/// The status bar's bar for a running transfer, with its percentage.
fn progress_bar(fraction: f32, c: Palette) -> gpui::Div {
    const WIDTH: f32 = 160.;
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(
            div()
                .w(px(WIDTH))
                .h(px(6.))
                .rounded(px(3.))
                .bg(rgb(c.line))
                .child(
                    div()
                        .h_full()
                        .w(px(WIDTH * fraction.clamp(0., 1.)))
                        .rounded(px(3.))
                        .bg(rgb(c.accent)),
                ),
        )
        .child(
            div()
                .text_color(rgb(c.muted))
                .whitespace_nowrap()
                .child(format!("{:.0}%", fraction * 100.)),
        )
}

fn drag_label(paths: &[PathBuf]) -> String {
    match paths {
        [only] => only
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| only.display().to_string()),
        _ => format!("{} items", paths.len()),
    }
}

fn attach_drop<E>(
    element: E,
    dest: PathBuf,
    highlight: bool,
    drop_color: u32,
    cx: &mut Context<Browser>,
) -> E
where
    E: InteractiveElement,
{
    let external_dest = dest.clone();
    let external_color = drop_color;
    let mut element = element
        .on_drop(cx.listener(move |this, drag: &FileDrag, window, cx| {
            let copy = window.modifiers().control;
            if window.modifiers().alt {
                this.ask_encrypt(drag.paths.clone(), dest.clone(), copy, window, cx);
                return;
            }
            this.accept_drop(drag.paths.clone(), dest.clone(), copy, cx);
        }))
        .on_drop(
            cx.listener(move |this, drag: &gpui::ExternalPaths, window, cx| {
                let paths = drag.paths().to_vec();
                let ours = this.outgoing_drag.take().is_some_and(|out| out == paths);
                let copy = !ours || window.modifiers().control;
                if window.modifiers().alt {
                    this.ask_encrypt(paths, external_dest.clone(), copy, window, cx);
                    return;
                }
                this.accept_drop(paths, external_dest.clone(), copy, cx);
            }),
        );
    if highlight {
        element = element
            .drag_over::<FileDrag>(move |style, _, _, _| style.bg(rgb(drop_color)))
            .drag_over::<gpui::ExternalPaths>(move |style, _, _, _| style.bg(rgb(external_color)));
    }
    element
}

/// A drive in the sidebar: its name and how full it is, then a bar that runs
/// from green when empty to red when full.
fn place_usage(label: String, space: fsops::DiskSpace, c: Palette, active: bool) -> gpui::Div {
    let fraction = space.fraction().clamp(0.0, 1.0);
    let color = usage::heat_color(fraction);
    let detail = rgb(if active { c.text } else { c.muted });
    div()
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(label),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .text_color(detail)
                        .child(format!("{:.0}%", fraction * 100.0)),
                ),
        )
        .child(
            div()
                .w_full()
                .h(px(4.))
                .rounded(px(2.))
                .bg(rgb(c.line))
                .child(
                    div()
                        .h_full()
                        .w(gpui::relative(fraction))
                        .rounded(px(2.))
                        .bg(rgb(color)),
                ),
        )
        .child(div().text_size(px(11.)).text_color(detail).child(format!(
            "{} free of {}",
            format::format_size(space.avail),
            format::format_size(space.used + space.avail)
        )))
}

/// What the preview pane shows for a MEGA path, and the local file behind it.
/// Local files on their way into MEGA with a movie among them, or in one of
/// the folders: these are encrypted by default.
fn movies_for_mega(sources: &[PathBuf], dest: &Path) -> bool {
    cloud::is_remote(dest)
        && !sources.iter().any(|path| cloud::is_remote(path))
        && crypt::has_movie(sources)
}

/// Where an encrypted file's bytes come from: the disk, the complete cached
/// copy of a MEGA file, or MEGA itself (one API call). Blocking.
fn encrypted_base(mega: &Mega, path: &Path) -> Result<SourceFactory, String> {
    let local = if cloud::is_remote(path) {
        let cache = cloud::cache_path(path);
        let size = mega.stat(path).map(|item| item.size);
        let cached = size.is_some() && std::fs::metadata(&cache).map(|meta| meta.len()).ok() == size;
        if !cached {
            return mega.open_stream(path);
        }
        cache
    } else {
        path.to_path_buf()
    };
    Ok(Arc::new(move || {
        Ok(Box::new(player::FileSource::open(&local)?) as Box<dyn ByteSource>)
    }))
}

fn mega_preview(mega: &Mega, path: &Path, show_hidden: bool) -> (Preview, Option<PathBuf>) {
    let Some(item) = mega.stat(path) else {
        return (Preview::Error("Not on MEGA".into()), None);
    };
    if item.is_dir {
        let mut names: Vec<(String, bool)> = mega
            .list(path)
            .unwrap_or_default()
            .into_iter()
            .map(|child| (child.name, child.is_dir))
            .collect();
        let hidden = names
            .iter()
            .filter(|(name, _)| model::is_hidden_name(name))
            .count();
        if !show_hidden {
            names.retain(|(name, _)| !model::is_hidden_name(name));
        }
        let dirs = names.iter().filter(|(_, dir)| *dir).count();
        let files = names.len() - dirs;
        names.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| model::natural_cmp(&a.0, &b.0)));
        names.truncate(500);
        return (
            Preview::Folder {
                names,
                dirs,
                files,
                hidden: if show_hidden { 0 } else { hidden },
            },
            None,
        );
    }
    if item.size > cloud::PREVIEW_LIMIT {
        // A large movie is not downloaded for a still: it plays on request.
        let movie = player::is_video(path) || crypt::is_encrypted_movie(path);
        let kind = if movie { Preview::Video } else { Preview::Binary };
        return (kind, None);
    }
    let local = cloud::cache_path(path);
    let cached = std::fs::metadata(&local).map(|meta| meta.len()).ok() == Some(item.size);
    if !cached {
        if let Err(err) = mega.download_quietly(path, &local) {
            return (Preview::Error(err), None);
        }
    }
    (preview::load(&local, show_hidden), Some(local))
}

fn phone_row(id: impl Into<gpui::ElementId>, label: String, color: u32, c: Palette) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .mx(px(8.))
        .px(px(8.))
        .py(px(4.))
        .rounded(px(4.))
        .cursor_pointer()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .text_color(rgb(color))
        .hover(move |style| style.bg(rgb(c.elevated)))
        .child(label)
}

fn section_label(text: &'static str, dim: u32) -> gpui::Div {
    div()
        .px(px(16.))
        .pt(px(8.))
        .pb(px(4.))
        .text_size(px(11.))
        .text_color(rgb(dim))
        .child(text)
}

fn dot(color: u32, on: bool) -> gpui::Div {
    div()
        .w(px(7.))
        .h(px(7.))
        .rounded(px(4.))
        .bg(if on { rgb(color) } else { rgba(0) })
}

fn kind_dot(kind: Kind, parent: bool, colors: Palette) -> gpui::Div {
    let color = if parent {
        colors.dim
    } else {
        match kind {
            Kind::Dir => colors.accent,
            Kind::Symlink => colors.link,
            Kind::File => colors.file,
            Kind::Other => colors.danger,
        }
    };
    div().w(px(8.)).h(px(8.)).rounded(px(2.)).bg(rgb(color))
}

fn prompt_message(prompt: &PromptState) -> String {
    match &prompt.kind {
        PromptKind::Quit { what, can_stop: true } => format!(
            "{what} is still running. Stop it and quit? What is done stays.   y quit   n keep working"
        ),
        PromptKind::Quit { what, can_stop: false } => format!(
            "{what} is still running. Quit when it is done?   y quit after   n keep working"
        ),
        PromptKind::Trash { paths } if paths.iter().any(|path| cloud::is_remote(path)) => {
            format!(
                "{} to MEGA's Rubbish Bin?   y confirm   n cancel",
                describe(paths, "Move")
            )
        }
        PromptKind::Trash { paths } => {
            format!("{}?   y confirm   n cancel", describe(paths, "Trash"))
        }
        PromptKind::Delete { paths } if paths.iter().any(|path| cloud::is_remote(path)) => {
            format!(
                "{} from MEGA for good?   y confirm   n cancel",
                describe(paths, "Delete")
            )
        }
        PromptKind::Delete { paths } => {
            format!("{}?   y confirm   n cancel", describe(paths, "Delete"))
        }
        PromptKind::EncryptAsk { transfer, saved } => {
            let keys = if *saved {
                "y with saved password   o other password   f forget saved"
            } else {
                "y encrypt"
            };
            let verb = if transfer.copy { "Copy" } else { "Move" };
            let into = transfer
                .dest
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| transfer.dest.display().to_string());
            format!(
                "{} into {into}, encrypted with a password?   {keys}   n plain {}   esc cancel",
                describe(&transfer.paths, verb),
                verb.to_lowercase()
            )
        }
        PromptKind::EncryptPassword(_) => format!(
            "{}|   at least {} characters. Without it the .age files cannot be opened.",
            "•".repeat(prompt.text.chars().count()),
            crypt::MIN_PASSWORD
        ),
        PromptKind::EncryptRemember { .. } => {
            "Remember this password on this computer, in the keyring?   y remember   n only this time   esc cancel"
                .into()
        }
        PromptKind::EncryptRepeat { .. } | PromptKind::NamesRepeat { .. } => format!(
            "{}|   once more, to be sure",
            "•".repeat(prompt.text.chars().count())
        ),
        PromptKind::NamesPassword { .. } => format!(
            "{}|   at least {} characters. It scrambles MEGA names and seals movies; keep it, or the names cannot be read.",
            "•".repeat(prompt.text.chars().count()),
            crypt::MIN_PASSWORD
        ),
        PromptKind::LinkOpen { ext, .. } if prompt.text.is_empty() => {
            format!("command for .{ext}|")
        }
        PromptKind::MegaPassword { email } => {
            format!(
                "{}|   for {email}. BeeFile keeps only the session, in your keyring.",
                "•".repeat(prompt.text.chars().count())
            )
        }
        PromptKind::PlayPassword { path, .. } => {
            format!(
                "{}|   of {}",
                "•".repeat(prompt.text.chars().count()),
                path.file_name().unwrap_or_default().to_string_lossy()
            )
        }
        PromptKind::PhoneImport { phone, found } => {
            let (head, tail) = prompt.text.split_at(prompt.cursor.min(prompt.text.len()));
            format!(
                "{head}|{tail}   {} new of {} on the {}, {}   enter start   esc cancel",
                found.new,
                found.total,
                phone.name,
                format::format_size(found.bytes)
            )
        }
        PromptKind::MegaEmail if prompt.text.is_empty() => {
            "|   the email of your MEGA account".into()
        }
        _ => {
            let cursor = prompt.cursor.min(prompt.text.len());
            let (head, tail) = prompt.text.split_at(cursor);
            format!("{head}|{tail}")
        }
    }
}

fn describe(paths: &[PathBuf], verb: &str) -> String {
    if paths.len() == 1 {
        let name = paths[0]
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| paths[0].display().to_string());
        format!("{verb} {name}")
    } else {
        format!("{verb} {} items", paths.len())
    }
}

fn prev_boundary(text: &str, cursor: usize) -> usize {
    text.char_indices()
        .map(|(index, _)| index)
        .take_while(|index| *index < cursor)
        .last()
        .unwrap_or(0)
}

fn next_boundary(text: &str, cursor: usize) -> usize {
    text.char_indices()
        .map(|(index, _)| index)
        .find(|index| *index > cursor)
        .unwrap_or(text.len())
}

const SCROLLBAR_PAD: f32 = 4.;

struct ScrollThumb {
    /// Distance from the top of the padded track.
    y: Pixels,
    height: Pixels,
    /// How far the thumb can move inside the track.
    travel: Pixels,
}

struct ScrollBar {
    thumb: ScrollThumb,
    thumb_bounds: Bounds<Pixels>,
}

/// Thumb geometry for a vertical scrollbar. `scrolled` is how far the content
/// has moved down, and `max_scroll` is the furthest it can go.
fn scroll_thumb(viewport: Pixels, max_scroll: Pixels, scrolled: Pixels) -> Option<ScrollThumb> {
    if max_scroll <= px(1.) || viewport <= px(16.) {
        return None;
    }
    let height = (viewport * (viewport / (viewport + max_scroll)))
        .max(px(24.))
        .min(viewport);
    let travel = (viewport - height).max(px(1.));
    let progress = (scrolled / max_scroll).clamp(0., 1.);
    Some(ScrollThumb {
        y: travel * progress,
        height,
        travel,
    })
}

fn scroll_bar(scroll: &ScrollHandle, track: Bounds<Pixels>) -> Option<ScrollBar> {
    let inset = px(SCROLLBAR_PAD);
    let port = scroll.bounds();
    let viewport = (port.size.height - inset * 2.).max(px(0.));
    let max_scroll = scroll.max_offset().height;
    let scrolled = (-scroll.offset().y).max(px(0.));
    let thumb = scroll_thumb(viewport, max_scroll, scrolled)?;
    let width = px(5.);
    let x = track.right() - width - px(1.);
    let y = port.top() + inset + thumb.y;
    let thumb_bounds = Bounds::from_corners(point(x, y), point(x + width, y + thumb.height));
    Some(ScrollBar {
        thumb,
        thumb_bounds,
    })
}

fn paint_scroll(
    track: Bounds<Pixels>,
    scroll: ScrollHandle,
    entity: Entity<Browser>,
    which: ScrollBarId,
    window: &mut Window,
) {
    window.on_mouse_event({
        let scroll = scroll.clone();
        let entity = entity.clone();
        move |event: &MouseDownEvent, phase, _, cx| {
            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                return;
            }
            let Some(bar) = scroll_bar(&scroll, track) else {
                return;
            };
            if !track.contains(&event.position) {
                return;
            }
            cx.stop_propagation();
            let offset = if bar.thumb_bounds.contains(&event.position) {
                scroll.offset().y
            } else {
                let inset = px(SCROLLBAR_PAD);
                let local =
                    event.position.y - (scroll.bounds().top() + inset) - bar.thumb.height * 0.5;
                let progress = (local / bar.thumb.travel).clamp(0., 1.);
                -(scroll.max_offset().height * progress)
            };
            scroll.set_offset(point(px(0.), offset));
            entity.update(cx, |this, cx| {
                this.scroll_drag = Some(ScrollDrag {
                    which,
                    grab_y: event.position.y,
                    start_offset: offset,
                });
                cx.notify();
            });
        }
    });
    window.on_mouse_event({
        let scroll = scroll.clone();
        let entity = entity.clone();
        move |event: &MouseMoveEvent, phase, _, cx| {
            if phase != DispatchPhase::Bubble || !event.dragging() {
                return;
            }
            let Some(drag) = entity.read(cx).scroll_drag else {
                return;
            };
            if drag.which != which {
                return;
            }
            let Some(bar) = scroll_bar(&scroll, track) else {
                return;
            };
            let max = scroll.max_offset().height;
            let delta = event.position.y - drag.grab_y;
            let next = (drag.start_offset - delta * (max / bar.thumb.travel)).clamp(-max, px(0.));
            if scroll.offset().y == next {
                return;
            }
            scroll.set_offset(point(px(0.), next));
            cx.notify(entity.entity_id());
        }
    });
    window.on_mouse_event({
        let entity = entity.clone();
        move |event: &MouseUpEvent, phase, _, cx| {
            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                return;
            }
            entity.update(cx, |this, cx| {
                if this.scroll_drag.take().is_some() {
                    cx.notify();
                }
            });
        }
    });
}

fn simple_word_left(text: &str, cursor: usize) -> usize {
    let cursor = cursor.min(text.len());
    let head = text[..cursor].trim_end();
    match head.rfind(char::is_whitespace) {
        Some(index) => {
            let width = head[index..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(0);
            index + width
        }
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use gpui::px;

    use super::scroll_thumb;

    #[test]
    fn no_thumb_when_the_list_fits() {
        assert!(scroll_thumb(px(200.), px(0.), px(0.)).is_none());
    }

    #[test]
    fn thumb_rests_at_the_ends_of_the_track() {
        let top = scroll_thumb(px(100.), px(100.), px(0.)).unwrap();
        let bottom = scroll_thumb(px(100.), px(100.), px(100.)).unwrap();
        assert!(top.y < px(0.5));
        assert!(bottom.y > top.y);
        assert!((bottom.y + bottom.height - px(100.)).abs() < px(0.5));
    }
}
