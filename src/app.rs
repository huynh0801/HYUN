//! Application state, event handling, and interface painting.
//!
//! The important rule: every event enters a queue and is handled one at a time in `drain`. Menus and dialogs (which
//! run their own message loop) run as a `Modal` after the borrow of `APP` is released, so it is never borrowed
//! twice.
use crate::engine::{self, Env, View};
use crate::gfx::*;
use crate::google::Account;
use crate::icon;
use crate::keys;
use crate::lang::{self, tr, trf};
use crate::update;
use crate::scene;
use crate::store::{self, *};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};
use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2Controller, ICoreWebView2DownloadOperation};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Controls::SetWindowTheme;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[path = "dl.rs"]
pub(crate) mod dl;
#[path = "elements.rs"]
pub(crate) mod elements;
#[path = "ext.rs"]
mod ext;
#[path = "intro.rs"]
mod intro;
#[path = "ui.rs"]
mod ui;
#[path = "sync.rs"]
mod sync;

thread_local! {
    pub static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static QUEUE: RefCell<VecDeque<Ev>> = const { RefCell::new(VecDeque::new()) };
    pub static MAIN: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    /// True while the address box text is changed by the program instead of the user.
    pub static SETTING_TEXT: Cell<bool> = const { Cell::new(false) };
    /// A menu or dialog is open.
    pub static POP_OPEN: Cell<bool> = const { Cell::new(false) };
    /// The dialog that waits for a new shortcut is open, so Alt with a key belongs to it.
    pub static KEYS_WAIT: Cell<bool> = const { Cell::new(false) };
    /// Full screen is active, so Esc means leaving it.
    static FULL: Cell<bool> = const { Cell::new(false) };
    /// Interface size in percent, for the smallest window size: Windows asks for it before `APP` exists.
    static PERCENT: Cell<i32> = const { Cell::new(100) };
    /// True while Work Mini Mode is active so `WM_GETMINMAXINFO` permits ultra-small sizes (`220x160`).
    static MINI_FLAG: Cell<bool> = const { Cell::new(false) };
    /// Text color, background, and brush of the address box. Kept apart from `APP` because Windows also asks for
    /// them while `APP` is borrowed (the box would turn white if that failed).
    pub static EDIT_COLORS: Cell<(COLORREF, COLORREF, HBRUSH)> =
        const { Cell::new((COLORREF(0), COLORREF(0), HBRUSH(std::ptr::null_mut()))) };
}

pub const WM_DRAIN: u32 = WM_APP + 1;
/// Sent by the painting thread when the wallpaper is finished.
pub const WM_SCENE: u32 = WM_APP + 2;
/// Sent by the Google sign-in thread when it is finished.
pub const WM_LOGIN: u32 = WM_APP + 3;
/// Sent by the update thread when it has news.
pub const WM_UPDATE: u32 = WM_APP + 4;
/// Sent by the extension thread when its download is finished.
pub const WM_EXT: u32 = WM_APP + 5;

pub const WM_SYNC: u32 = WM_APP + 6;
/// Sent by the translation thread when its answer is ready.
pub const WM_TRANSLATE: u32 = WM_APP + 7;
/// Sent by a media probe when its answer is ready.
pub const WM_MEDIA: u32 = WM_APP + 8;
/// The user clicked or closed a website's notification.
pub const WM_NOTE: u32 = WM_APP + 9;
/// Tab, the playlist that was read, and what it holds.
type MediaReply = (u64, String, Vec<crate::media::MediaItem>);
type Painted = (String, i32, i32, Vec<u32>);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Cmd {
    NewTab, CloseTab, Reopen, NextTab, PrevTab, TabN(usize), FocusUrl, Reload, Back, Forward, Home,
    Star, History, Bookmarks, Downloads, Settings, Memory, Private, ToggleBar, Fullscreen, Print, SavePage,
    ZoomIn, ZoomOut, ZoomReset, Quit, Burn, Unfull,
    Pip, SideTabs, Extensions, Reader, Translate, Media, MiniMode, BossKey,
}

pub enum ExtEv {
    /// The user agreed to install the extension that was prepared.
    Install(String),
    /// The engine finished loading it, or refused it.
    Added(String, windows::core::Result<bool>),
    /// An extension from a developer folder finished reloading.
    Reloaded(String, windows::core::Result<()>),
    Remove(String),
    Gone(String),
    Open(String),
    /// Pin an extension icon to the toolbar, or unpin it.
    Pin(String),
    /// Turn an extension on or off.
    Switch(String),
    /// Restart the web engine so that the tab audio permission takes effect.
    Restart,
    /// Ask for confirmation before removing an extension.
    Confirm(String),
    /// Its small window lost focus.
    Blur(isize),
    Size(i32, i32),
}

pub enum Ev {
    EnvReady(windows::core::Result<Env>),
    ViewReady(u64, windows::core::Result<ICoreWebView2Controller>),
    EngineDied,
    Title(u64, String),
    Source(u64, String, bool),
    Loading(u64),
    /// Finished loading: whether it worked, and the engine's error code.
    Loaded(u64, bool, i32),
    HeapCleaned(u64, Instant),
    Nav(u64, bool, bool),
    Favicon(u64, Option<Image>, Vec<u8>),
    SiteMode(u64, String, crate::shield::Mode),
    ShieldReady(bool),
    /// Cold-start first-page DNR extension load result (`ok = true` only when WebView2 loaded full ruleset).
    ShieldFirst(u64, bool),
    /// True WebView2 renderer PID map (`FrameId -> renderer PID`) from `GetProcessExtendedInfos`.
    FramePids(HashMap<u32, u32>),
    ListenReady(u64, bool),
    ListenStatus(u64, engine::Listen),
    Audio(u64, bool),
    /// Boolean-only tab protection flags (dirty form, upload, WebRTC/cam/mic call, video).
    /// Third arg: `None` for main frame, `Some(fid)` for an independent child iframe.
    Protect(u64, u8, Option<u64>),
    /// Actual async result of `ICoreWebView2_3::TrySuspend` (`true` only when WebView2 confirmed suspension).
    Suspended(u64, bool),
    /// Quick WebEco 2.0 mode switch from toolbar meter menu or Resource Manager.
    EcoMode(crate::sysmem::EcoMode),
    /// Export / restore SHA-256 verified profile backup (non-sensitive data only).
    BackupProfile(PathBuf),
    RestoreProfile(PathBuf),
    /// Deferred secondary startup work (downloads, icons, account, sync, initial memory sample).
    PostStartup,
    Download(u64, i32),
    PageFullscreen(u64, bool),
    OpenTab(u64, String),
    /// Open a link in a new tab without switching to it.
    OpenBack(u64, String),
    /// Search for the text selected on the page.
    Search(u64, String),
    /// Translate the text selected on the page; the answer shows at this point of the page.
    TrText(u64, String, POINT),
    /// An input method is about to take back typed letters.
    UrlRetype,
    SearchEdit(usize),
    Readable(u64, bool),
    /// This tab's startup scripts are registered, so its first page may open.
    First(u64),
    /// Ctrl+Enter in the address box.
    UrlCom,
    MarkRename(usize),
    CloseTab(u64),
    ForceClose(u64),
    CloseOthers(u64),
    /// Right-click on a page, the choice of an entry, and an entry that opens more of them.
    PageMenu(u64, engine::PageMenu),
    PagePick(Rc<engine::PageAsk>, i32),
    PageMore(engine::PageMenu),
    ApplyElements(u64),
    PickElement(u64, String, POINT),
    EditElements(u64, String, elements::Edit),
    /// A website asks to show notifications, the user allows it (or takes that back), one arrives, and the user
    /// clicks or closes it.
    NoteAsk(u64, engine::NoteAsk, String, bool),
    NoteAllow(engine::NoteAsk, String),
    NoteForget(String),
    /// Open the notification settings of Windows.
    WinNotes,
    Note(crate::note::Message),
    NoteAnswer(usize, bool),
    /// A DevTools window appeared, or the colors changed.
    Inspector,
    /// Close the tabs before (`false`) or after (`true`) this one.
    CloseSide(u64, bool),
    Duplicate(u64),
    Mute(u64),
    Pin(u64),
    Group(u64, u8),
    GroupMenu(u64),
    NewGroup(u64),
    Recolor(u8, u8),
    RenameGroup(u8),
    Collapse(u8),
    /// Open the user profile submenu.
    ProfileMenu,
    /// Move (relaunch) to a named profile; "default" is the main one.
    SwitchProfile(String),
    /// Dialog for creating a new profile.
    NewProfile,
    DelBookmark(usize),
    OpenMark(String),
    /// Open the Bookmarks page at this folder.
    MarkDir(String),
    MoveMenu(usize),
    MoveMark(usize, String),
    FolderNew(usize),
    FolderRename(usize),
    FolderOpen(String),
    /// Move everything out of a folder.
    FolderFree(String),
    FolderAsk(String),
    FolderDel(String),
    DelHistory(usize),
    Wallpaper(String),
    UseRegularWallpaper,
    PickedImage(PathBuf),
    ClearHistory,
    ClearData,
    Cmd(Cmd),
    Go(String),
    Size(bool),
    Moved,
    Dpi(u32),
    Focus,
    Save,
    Tick,
    EcoTick,
    SceneReady,
    MouseDown(i32, i32, u8),
    MouseUp(i32, i32),
    MouseMove(i32, i32, bool),
    MouseLeave,
    Wheel(i32),
    UrlTyped,
    UrlEnter,
    UrlEsc,
    UrlArrow(i32),
    UrlBlur,
    /// The bookmark search box changed, or gained or lost the focus.
    Seek,
    SeekFocus,
    SeekOpen,
    SeekClear,
    /// Scroll one of Madify's own pages with this key.
    Scroll(u16),
    SuggestClick(i32),
    Anim,
    Theme,
    /// Put every other tab to sleep now.
    Douse,
    /// Open settings at a given section.
    Section(usize),
    /// Refill the time of an Ember tab.
    Refuel(u64),
    PickImage,
    ForceQuit,
    PopMove(i32, i32),
    PopClick(i32, i32),
    PopKey(u16),
    PopBlur,
    DlNew(u64, ICoreWebView2DownloadOperation),
    /// A download that waits for the user to choose where to save it.
    DlAsk(engine::DlAsk),
    /// The zoom of a page changed without Madify's buttons.
    Zoomed(u64),
    DlTick,
    /// The side tab bar should widen or shrink.
    SideTick,
    /// The mouse's "back" side button was pressed over a web page, at this point.
    WebBack(i32, i32),
    LoginDone,
    SyncDone,
    Update,
    /// The first page has content: the background returns to the web's default white.
    Dom(u64),
    /// Check whether the cursor touches the top edge in full screen.
    Peek,
    Key(u16),
    /// Picture-in-picture result: turned on, or turned off. Both false means it failed.
    Pip(u64, bool, bool),
    /// Import bookmarks from another browser's file.
    Import(PathBuf),
    /// Read passwords from an exported file, then add them once the user agrees.
    PassFile(PathBuf),
    PassGo(Vec<crate::passwords::Login>),
    /// Choose a bookmark file to import, and save the bookmarks to a file.
    ImportFile,
    ExportMarks(PathBuf),
    Ext(ExtEv),
    ExtMsg,
    /// A `.crx` package was caught among the downloads: install it as an extension.
    InstallCrx(String),
    /// Open the dialog for choosing a `.crx` file on the computer.
    LoadCrx,
    /// Choose the folder of an extension under development.
    LoadFolder,
    FolderPicked(PathBuf),
    DownloadDir(PathBuf),
    /// Right-click in the address box, and the choices there.
    EditMenu,
    EditDo(u32),
    /// Show or hide one toolbar button.
    Tool(u8),
    /// Show or hide one part of the start page.
    HomePart(u8),
    /// This site may or may not be put to sleep.
    Awake(String),
    PasteGo,
    /// A request or message from the translation script on a page, and the answer to it.
    TrReq(u64, String),
    TrMsg,
    TrPage,
    TrRestore,
    TrQuick,
    TrLang(String),
    /// A `.crx` file was chosen: read and install it.
    CrxPicked(PathBuf),
    /// The network delivered a video, a sound, or a playlist to this tab.
    MediaFound(u64, crate::media::MediaItem),
    /// The page's answer to `ask_media`.
    MediaPage(u64, serde_json::Value),
    /// Read this playlist, with the cookies for its address.
    MediaProbe(u64, crate::media::MediaItem, String),
    MediaMsg,
    MediaDl(crate::media::MediaItem),
    /// Start the download: cookies, and whether it may be listed on disk.
    MediaGo(crate::media::MediaItem, String, bool),
    /// The same, into a folder the user just chose.
    MediaTo(crate::media::MediaItem, String, bool, PathBuf),
    /// Global Windows hotkey (Boss Key) pressed from any application.
    BossToggle,
}

/// A file the user is asked to place.
pub enum Save {
    File(engine::DlAsk),
    /// From the media menu, with its cookies and whether it may be listed on disk.
    Media(crate::media::MediaItem, String, bool),
}

/// What the running engine was started with: the extension that may capture audio, no disk cache, no graphics card.
#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct EngineSet(String, bool, #[serde(default)] bool);

pub enum Modal {
    MainMenu,
    TabMenu(u64, bool),
    /// The page's right-click menu, for this tab. 0: the contents of one of its entries.
    PageMenu(u64, engine::PageMenu),
    GroupMenu(u64),
    ProfileMenu,
    ShieldMenu,
    MarkMenu(usize),
    /// Folder contents, folder options, and the choice of a destination folder.
    FolderList(usize),
    FolderMenu(usize),
    MoveMenu(usize),
    /// Bookmarks that do not fit on the bar, starting at this index.
    MoreMarks(usize),
    AskFolder(String),
    AskNotes(engine::NoteAsk, String),
    NotesOff,
    WallMenu,
    ImportMenu,
    ImportFile,
    ImportPass,
    AskPass(Vec<crate::passwords::Login>, usize),
    ExportMarks,
    BackupProfile,
    RestoreProfile,
    AskEngineRestart,
    RowMenu(usize),
    ExtMenu,
    TranslateMenu,
    MediaMenu,
    /// Right-click menu of one extension icon on the toolbar.
    ExtOne(usize),
    AskExt(String, crate::crx::Info),
    AskExtRestart(String),
    AskExtGone(String),
    Meter,
    PickImage,
    LoadCrx,
    LoadFolder,
    DownloadDir,
    SaveAs(Save),
    LoadMenu,
    ToolMenu,
    HomeMenu,
    EditMenu,
    Msg(String),
    ConfirmClose(u64),
    ConfirmQuit,
    ConfirmClearHistory,
    ConfirmClearData,
    Private,
    Destroy,
}

/// Control number of the bookmark search box.
pub const SEEK_ID: i32 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Hit {
    Tab(u64), TabClose(u64), TabAudio(u64), NewTab, Side, Back, Forward, Reload, Home, Star, Reader, Translate, Media, Listen, SiteShield, Menu, Omni, Tool(u8),
    Mark(usize), Folder(usize), MoreMarks(usize), Wall, Row(usize), RowDel(usize), ClearHistory, AddMark, Seek, SeekClear, Bar,
    Close, Max, Min, MiniUrl, MiniAlpha, MiniExit, Meter, DouseBtn, EcoCycle, Burn, Shield, Nav(usize), Set(u8, u8), Group(u8),
    Downloads, PickDns, Upgrade, NoNews, Dl(usize, u8), Ext(usize, u8), Intro(u8), Login, Logout,
}

#[derive(Clone, Copy, PartialEq)]
enum Page { Web, Home, History, Bookmarks, Settings, Memory, Downloads, Extensions }

impl Page {
    // Preserve legacy session URLs. The last column is the public address.
    const INTERNAL: [(Page, &'static str, &'static str, &'static str); 7] = [
        (Page::Home, "madify://home", "Tab baru", "hyun://home"),
        (Page::History, "madify://history", "Riwayat", "hyun://history"),
        (Page::Bookmarks, "madify://bookmarks", "Bookmark", "hyun://bookmarks"),
        (Page::Settings, "madify://settings", "Pengaturan", "hyun://settings"),
        (Page::Memory, "madify://memory", "Pemakaian memori", "hyun://memory"),
        (Page::Downloads, "madify://downloads", "Unduhan", "hyun://downloads"),
        (Page::Extensions, "madify://extensions", "Ekstensi", "hyun://extensions"),
    ];
    fn from_url(u: &str) -> Page {
        let u = u.trim_end_matches('/').to_ascii_lowercase();
        // Old names from pre-release versions, so that saved tabs still open.
        let u = match u.as_str() {
            "madify://riwayat" => "madify://history",
            "madify://bookmark" => "madify://bookmarks",
            "madify://pengaturan" => "madify://settings",
            "madify://memori" => "madify://memory",
            "madify://unduhan" => "madify://downloads",
            u => u,
        };
        Self::INTERNAL.iter().find(|p| p.1 == u).map_or(Page::Home, |p| p.0)
    }
    fn info(self) -> Option<&'static (Page, &'static str, &'static str, &'static str)> {
        Self::INTERNAL.iter().find(|p| p.0 == self)
    }
}

struct Tab {
    id: u64,
    /// Address of an extension's new tab page. Not shown in the address box.
    blank: String,
    /// The tab that opened this one in the background.
    opener: u64,
    /// The page is suitable for Reader Mode.
    readable: bool,
    media: Vec<crate::media::MediaItem>,
    /// Answers still expected before the media menu opens.
    media_wait: u32,
    page: Page,
    url: String,
    /// Unsubmitted text typed into the address box while on this tab, preserved across tab switches.
    draft_url: Option<String>,
    title: String,
    icon: Option<Rc<Image>>,
    view: Option<View>,
    creating: bool,
    shown: bool,
    /// The page could not be opened: title and explanation.
    err: Option<(&'static str, &'static str)>,
    loading: bool,
    back: bool,
    fwd: bool,
    audio: bool,
    muted: bool,
    downloads: i32,
    seen: Instant,
    /// Its video is showing in a small window, so this tab is not put to sleep.
    pip: bool,
    /// Ember tab: when this tab burns out.
    burn: Option<Instant>,
    /// Pinned tab: shown compactly on the left and never put to sleep.
    pinned: bool,
    /// Color group, 0 = no group, 1..=6 = color.
    group: u8,
    /// The page is showing a translation, or is still being translated.
    translated: bool,
    translating: bool,
    /// Ticks left until the memory left over from loading the page is cleaned up; 0 = none.
    tidy: u8,
    /// Timestamp while an async HeapProfiler.collectGarbage call is in flight (prevents premature LOW trim before GC completes; auto-expires after 10s).
    tidying: Option<Instant>,
    /// A new page has just appeared, so a zoom change comes from the engine and not from the user.
    zoom_due: bool,
    tidied: Option<Instant>,
    // Separate the maintenance cooldown from a short-lived foreground memory target.
    eco_since: Option<Instant>,
    trim_pending: bool,
    // Minimum working set during watch playback. Only armed after a WebEco YouTube collection.
    video_floor_mb: Option<u64>,
    // Number of gentle working-set trims completed on this watch page since load.
    video_trims: u8,
    /// Privacy-preserving boolean activity flags tracked independently for main frame and each child iframe
    /// so main-frame updates never wipe iframe protection and closed/finished iframes release cleanly.
    protect_main: crate::sysmem::TabProtect,
    protect_subs: HashMap<u64, crate::sysmem::TabProtect>,
}

impl Tab {
    fn new(id: u64, url: &str, title: &str, blank: String, icon: Option<Rc<Image>>) -> Self {
        let internal = url.starts_with("madify://");
        Self {
            id, blank, opener: 0, readable: false, media: Vec::new(), media_wait: 0,
            page: if internal { Page::from_url(url) } else { Page::Web },
            url: if internal { String::new() } else { url.into() },
            draft_url: None,
            title: if internal { String::new() } else if title.is_empty() { host_of(url).into() } else { title.into() },
            icon,
            view: None, creating: false, shown: false, err: None, loading: false, back: false, fwd: false,
            audio: false, muted: false, downloads: 0, seen: Instant::now(), pip: false, burn: None, pinned: false, group: 0,
            translated: false, translating: false, tidy: 0, tidying: None, zoom_due: false, tidied: None, eco_since: None, trim_pending: false, video_floor_mb: None, video_trims: 0,
            protect_main: crate::sysmem::TabProtect::default(),
            protect_subs: HashMap::new(),
        }
    }

    fn protect(&self) -> crate::sysmem::TabProtect {
        self.protect_subs.values().fold(self.protect_main, |acc, &p| acc.merge(p))
    }

    fn clear_protect(&mut self) {
        self.protect_main = crate::sysmem::TabProtect::default();
        self.protect_subs.clear();
    }

    fn set_draft_url(&mut self, text: &str) {
        self.draft_url = (text != self.address()).then(|| text.to_owned());
    }

    fn display_address(&self) -> &str {
        self.draft_url.as_deref().unwrap_or_else(|| self.address())
    }

    fn apply_protect(&mut self, p: crate::sysmem::TabProtect, frame: Option<u64>) {
        match frame {
            None => self.protect_main = p,
            Some(fid) => {
                if p == crate::sysmem::TabProtect::default() {
                    self.protect_subs.remove(&fid);
                } else if self.protect_subs.len() < 128 || self.protect_subs.contains_key(&fid) {
                    self.protect_subs.insert(fid, p);
                }
            }
        }
    }

    fn protect_reason(&self, awake: &[String]) -> Option<&'static str> {
        let p = self.protect();
        if p.call {
            Some("Cuộc gọi")
        } else if p.uploading || self.downloads > 0 {
            Some("Tải tệp")
        } else if p.dirty {
            Some("Biểu mẫu")
        } else if self.pip {
            Some("PiP")
        } else if self.audio {
            Some("Âm thanh")
        } else if self.pinned {
            Some("Đã ghim")
        } else if store::on_site(awake, &self.url) {
            Some("Ngoại lệ")
        } else {
            None
        }
    }

    fn tidy_in_flight(&self, now: Instant) -> bool {
        self.tidying.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(10))
    }

    fn forget_media(&mut self) {
        self.media = Vec::new();
        self.media_wait = 0;
    }
    /// `awake`: sites that must not be put to sleep.
    fn can_sleep(&self, awake: &[String]) -> bool {
        self.view.as_ref().is_some_and(|v| !v.suspended && !v.suspending) && self.can_suspend(awake)
    }

    /// Strict P0 guard for suspending (TrySuspend) or trimming a background tab.
    fn can_suspend(&self, awake: &[String]) -> bool {
        !self.shown
            && !self.pinned
            && !self.audio
            && !self.pip
            && !self.loading
            && self.downloads == 0
            && !self.protect().blocks_suspend()
            && !store::on_site(awake, &self.url)
    }

    /// Strict P0 guard for discarding (dropping the WebView). Never drops dirty forms, uploads, calls, or active video.
    fn can_discard(&self, awake: &[String]) -> bool {
        self.can_suspend(awake) && !self.protect().blocks_discard()
    }

    // Match the actual page, including YouTube's in-page navigations. Don't lower the
    // target during startup, calls, uploads, or when a video has been detached into a PiP window.
    fn eco_allowed(&self, set: &Settings) -> bool {
        let p = self.protect();
        if self.loading || self.pip || self.downloads != 0 || self.translating || self.err.is_some()
            || p.uploading || p.call
            || self.page != Page::Web || store::on_site(&set.awake, &self.url) {
            return false;
        }
        if set.web_eco {
            return self.url.starts_with("https://") || self.url.starts_with("http://");
        }
        set.youtube_eco && self.youtube_watch()
    }

    fn youtube_watch(&self) -> bool {
        engine::youtube_watch(&self.url)
    }

    // Never run recurring pressure cleanup on a media or call tab, including muted YouTube.
    fn media_active(&self) -> bool {
        let p = self.protect();
        self.audio || self.pip || p.call || p.video_playing || !self.media.is_empty() || self.youtube_watch()
    }

    // Return to normal right after the 2s pulse (edge-triggered by WebView2 on NORMAL -> LOW).
    // A newly foregrounded tab must never inherit a background cleanup.
    fn eco_active(&self, set: &Settings, now: Instant) -> bool {
        self.tidy == 0 && self.eco_since.is_some_and(|at| self.seen <= at && now.saturating_duration_since(at) < Duration::from_secs(2))
            && self.eco_allowed(set)
    }

    fn after_collection(&mut self, set: &Settings, started: Instant, now: Instant, quiet: bool) {
        if self.shown && self.tidied == Some(started) && self.seen <= started && self.tidy == 0
            && now.saturating_duration_since(started) < Duration::from_secs(2)
            && self.eco_allowed(set) {
            self.trim_pending = !quiet;
            self.video_floor_mb = (set.web_eco && self.youtube_watch()).then_some(u64::MAX);
            self.video_trims = 0;
            if quiet { self.eco_since = Some(now); }
        }
    }

    // If input interrupted the callback, retry the trim alone on an idle tick.
    fn finish_pending_trim(&mut self, set: &Settings, now: Instant, quiet: bool) {
        if !self.trim_pending { return; }
        let eligible = self.shown && self.tidy == 0 && self.eco_allowed(set)
            && self.tidied.is_some_and(|at| self.seen <= at && now.saturating_duration_since(at) < Duration::from_secs(20));
        self.trim_pending = eligible && !quiet;
        if eligible && quiet { self.eco_since = Some(now); }
    }

    // A watch page builds the player, recommendations and comments in separate bursts.
    // Sample the existing process-tree total on the regular tick and adapt cooldown/rebound
    // thresholds to real Windows memory pressure and power state (with hysteresis).
    // Never force another JS collection or change the player's buffer or resolution.
    fn finish_video_startup(&mut self, set: &Settings, now: Instant, total_mb: u64, idle: bool, policy: &crate::sysmem::AdaptivePolicy) -> bool {
        let Some(floor) = self.video_floor_mb else { return false };
        if self.trim_pending { return false; }
        let Some(at) = self.eco_since else {
            self.video_floor_mb = None;
            return false;
        };
        let age = now.saturating_duration_since(at);
        if !self.shown || self.seen > at || self.tidy != 0
            || !set.web_eco || !self.youtube_watch() || !self.eco_allowed(set)
            || self.view.as_ref().is_some_and(|v| v.listen.enabled()) {
            self.video_floor_mb = None;
            return false;
        }
        if age >= Duration::from_secs(3) && total_mb > 0 {
            let due = if self.video_trims == 0 {
                age >= Duration::from_secs(policy.video_startup_wait_secs)
                    && (total_mb.saturating_sub(floor) >= policy.video_startup_rebound_mb || total_mb >= policy.video_startup_trigger_mb)
            } else {
                age >= Duration::from_secs(policy.video_steady_cooldown_secs)
                    && total_mb.saturating_sub(floor) >= policy.video_steady_rebound_mb
                    && total_mb >= policy.video_steady_min_mb
            };
            if idle && due {
                self.video_trims = self.video_trims.saturating_add(1);
                self.video_floor_mb = Some(u64::MAX);
                self.eco_since = Some(now);
                return true;
            }
            self.video_floor_mb = Some(floor.min(total_mb));
        }
        false
    }

    // Reclaim again only under sustained pressure, with an adaptive cooldown for busy SPAs.
    fn needs_reclaim(&self, set: &Settings, now: Instant, cooldown_secs: u64) -> bool {
        set.web_eco && self.shown && self.tidy == 0 && !self.media_active()
            && self.tidied.is_some_and(|at| now.saturating_duration_since(at.max(self.seen)) >= Duration::from_secs(cooldown_secs))
            && self.eco_allowed(set)
    }

    #[cfg(test)]
    fn idle_candidate(&self, awake: &[String]) -> bool {
        self.can_suspend(awake)
    }
    fn session_url(&self) -> &str {
        self.page.info().map_or(&self.url, |p| p.1)
    }

    fn matches_saved(&self, saved: &store::SavedTab) -> bool {
        self.session_url() == saved.url && self.title == saved.title
            && self.pinned == saved.pinned && self.group == saved.group
    }

    fn address(&self) -> &str {
        match self.page.info() {
            Some((Page::Home, ..)) => "",
            Some(p) => p.3,
            None if self.url == "about:blank" => "",
            None if !self.blank.is_empty() && self.url.starts_with(&self.blank) => "",
            None => &self.url,
        }
    }
    fn label(&self) -> &str {
        match self.page.info() {
            Some(p) => tr(p.2),
            None if self.title.is_empty() => &self.url,
            None => &self.title,
        }
    }
}

#[derive(Clone, Copy)]
struct Colors { bar: u32, field: u32, text: u32, dim: u32, hover: u32, page: u32 }

/// Colors of the bar, cards, and background for one theme: a neutral base mixed with the theme's own color. Light
/// mode is deliberately soft gray instead of white, so that it does not glare.
fn colors(theme: usize, dark: bool, black: bool) -> Colors {
    let tint = ui::THEMES[theme.min(ui::THEMES.len() - 1)].3;
    let m = |base: u32, t: f32| ui::lerp(base, tint, t);
    if black {
        // Pure black: OLED pixels are really off.
        Colors { bar: 0, field: m(0x121115, 0.10), text: 0xebe8f0, dim: m(0xb4b1ba, 0.12), hover: m(0x2a292f, 0.22), page: 0 }
    } else if dark {
        Colors { bar: m(0x141318, 0.08), field: m(0x232228, 0.13), text: 0xebe8f0, dim: m(0xb4b1ba, 0.12), hover: m(0x323138, 0.22), page: m(0x0f0e12, 0.045) }
    } else {
        Colors { bar: m(0xd3d1d7, 0.10), field: m(0xecebee, 0.05), text: 0x2f2b36, dim: m(0x48444f, 0.12), hover: m(0xc3c1c9, 0.18), page: m(0xdddbe0, 0.07) }
    }
}
/// Height of the notification card below the toolbar.
const NOTICE: i32 = 66;

struct Fonts { ui: Font, semi: Font, title: Font, hello: Font, big: Font, bold: Font, small: Font, icon: Font, clock: Font, head: Font, tiny: Font }

impl Fonts {
    fn new(d: i32) -> Self {
        let s = |v: i32| v * d / 96;
        Self {
            ui: Font::new(s(13), 400, false),
            semi: Font::new(s(13), 400, false),
            title: Font::new(s(18), 400, false),
            hello: Font::new(s(42), 300, false),
            big: Font::new(s(30), 400, true),
            bold: Font::new(s(14), 400, false),
            small: Font::new(s(12), 400, false),
            icon: Font::new(s(14), 400, true),
            clock: Font::new(s(88), 300, false),
            tiny: Font::new(s(10), 400, true),
            head: Font::new(s(26), 350, false),
        }
    }
}

pub struct App {
    hwnd: HWND,
    pub edit: HWND,
    popup: HWND,
    dir: PathBuf,
    private: bool,
    set: Settings,
    marks: Vec<Bookmark>,
    /// The folder open on the Bookmarks page; empty at the top level.
    mark_dir: String,
    /// Search box of the bookmark page, and the text in it.
    seek_box: HWND,
    seek: String,
    /// The page the search words belong to.
    seek_page: Page,
    /// Where the scroll bar was picked up: the cursor and the scroll position at that moment.
    bar_from: (i32, i32),
    /// The bookmark being moved, or whose folder is being renamed, through a dialog.
    mark_for: usize,
    /// The settings row drawn last: its bottom edge and its color. A row that starts right there joins its card.
    last_row: std::cell::Cell<(i32, u32)>,
    /// Settings rows are drawn on the page itself, without cards.
    flat: std::cell::Cell<bool>,
    /// Settings show every wallpaper instead of three.
    walls_all: bool,
    history: Vec<Visit>,
    history_dirty: bool,
    saved_session: Option<Session>,
    elements: elements::Rules,
    private_elements: elements::Rules,
    save_warned: bool,
    env: Option<Env>,
    env_creating: bool,
    profile_reads: Option<engine::ProfileReads>,
    last_death: Option<Instant>,
    tabs: Vec<Tab>,
    active: usize,
    tracker: crate::sysmem::TabTracker,
    next_id: u64,
    closed: Vec<(String, String)>,
    /// Site logos by host, read from disk when first drawn; see `logo`. `None`: this site has no saved logo.
    icons: std::cell::RefCell<HashMap<String, Option<Rc<Image>>>>,
    /// Hosts whose logo has been requested since Madify was opened.
    icons_asked: std::collections::HashSet<String>,
    history_icons_busy: bool,
    history_checked: HashMap<String, Instant>,
    /// Latest favicon PNG bytes per host, saved when the site is bookmarked.
    fav_bytes: HashMap<String, Vec<u8>>,
    /// List of tab groups (index = group id - 1).
    groups: Vec<store::Group>,
    modals: Vec<Modal>,
    /// The screen's DPI with the chosen interface size applied; everything Madify draws uses this one.
    dpi: i32,
    screen_dpi: i32,
    fonts: Fonts,
    pub dark: bool,
    edit_brush: HBRUSH,
    /// Only set while drawing the bars. The native address edit keeps its theme colors.
    bar_ink: Option<Colors>,
    hits: Vec<(RECT, Hit)>,
    mini_hits: Vec<(RECT, Hit)>,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    /// What is being pressed, and whether it has been dragged: releasing it is then no longer a click.
    held: RECT,
    dragged: bool,
    /// The address was just copied; the check mark goes away on the next click.
    pub(super) copied: bool,
    tab_w: i32,
    scroll: i32,
    typed: bool,
    shown_url: (u64, String),
    edit_bounds: Option<(i32, i32, i32, i32)>,
    shown_title: Option<String>,
    sugg: Vec<Bookmark>,
    /// The last text typed in the address box, without the part Madify added.
    last_typed: String,
    /// The completed text in the address box, and the address it opens.
    fill: Option<(String, String)>,
    /// Which of the user's own search engines the dialog is about; none for a new one.
    search_for: Option<usize>,
    sugg_sel: i32,
    minimized: bool,
    page_full: bool,
    user_full: bool,
    windowed: Option<(isize, WINDOWPLACEMENT)>,
    /// Floating 28px Work Mini Mode overlay bar (floats on top of WebView2 with zero layout shift).
    mini_bar: HWND,
    /// Work Mini Mode state: always-on-top ultra-compact floating window.
    mini_mode: bool,
    /// Inline address box expanded inside the 28px Work Mini Mode bar.
    mini_url_open: bool,
    /// Normal window placement saved before entering Work Mini Mode.
    mini_saved: Option<WINDOWPLACEMENT>,
    /// Manual zoom chosen by the user while in Work Mini Mode (`None` = auto-fit to compact width).
    mini_zoom_override: Option<f64>,
    /// True while hidden from screen & taskbar by the Global Boss Key.
    boss_hidden: bool,
    /// Tab IDs that were unmuted before Boss Key muted them, restored on unhide.
    boss_muted_tabs: Vec<u64>,
    private_wall_override: bool,
    wall: Option<(String, Surface)>,
    /// Wallpaper key, client height, top strip and its average color for the toolbar text.
    bar_wall: Option<(String, i32, Surface, u32)>,
    painting: Option<std::sync::mpsc::Receiver<Painted>>,
    mem: Vec<engine::ProcMem>,
    /// Live `FrameId -> renderer PID` mapping from WebView2 `GetProcessExtendedInfos`.
    frame_pids: HashMap<u32, u32>,
    /// Automatic retry counter when cold-start adblock extension registration fails.
    shield_retries: u8,
    sys_health: crate::sysmem::SystemHealth,
    pressure_tier: crate::sysmem::PressureTier,
    minute: u16,
    content: RECT,
    menu: HWND,
    pop: Option<ui::Pop>,
    pop_closed: Option<(u8, Instant)>,
    /// Where on the screen the next menu opens, when that is not at the mouse.
    menu_at: Option<POINT>,
    /// Sites that asked to show notifications since Madify was opened.
    note_asked: Vec<String>,
    anim: HashMap<Hit, f32>,
    /// Switch positions 0..1: ad blocking, bookmarks bar, tab restore, Living Crater.
    tog: [f32; ui::TOGGLES],
    /// The cursor is over the compact side tabs, and whether that bar is currently widened.
    side_hot: bool,
    side_open: bool,
    side_scroll: i32,
    /// Width of the "Install in Madify" button in the address box.
    offer_w: i32,
    /// The tab last made sure to be visible in the side bar.
    side_seen: u64,
    place: Option<Place>,
    is_default: bool,
    spin: f32,
    /// Interval of the running animation timer; 0 = off.
    anim_ms: u32,
    /// Interval of the maintenance timer (5000ms active, 15000ms minimized).
    tick_ms: u32,
    post_startup_done: bool,
    section: usize,
    scroll_max: i32,
    thumbs: Vec<Surface>,
    own_thumb: Option<(String, Surface)>,
    /// Memory before dousing, MB saved (once measured), and start time.
    doused: Option<(u64, Option<u64>, Instant)>,
    /// Lava level of the Living Crater, 0 to 4.
    lava: i32,
    /// The bar is shown temporarily in full screen because the cursor touched the top edge.
    peek: bool,
    timers: (bool, bool),
    dls: Vec<dl::Dl>,
    intro: Option<intro::Intro>,
    account: Option<Account>,
    photo: Option<Rc<Image>>,
    login: Option<intro::Login>,
    /// Google refresh token (for sync through Drive), loaded from its encrypted file.
    refresh: Option<String>,
    syncing: Option<std::sync::mpsc::Receiver<sync::SyncMsg>>,
    /// Timestamp of the last data version we know to be on Drive.
    synced_at: u64,
    /// Fingerprint of the synced files at the last push or pull (to detect changes).
    sync_hash: u64,
    /// 0 idle, 1 syncing, 2 finished, 3 failed.
    sync_state: u8,
    /// When the last periodic sync ran. None = run it on the next tick.
    last_sync: Option<Instant>,
    /// The new version on offer, and whether its installer is being downloaded.
    news: Option<update::News>,
    fetching: bool,
    upd: Option<std::sync::mpsc::Receiver<update::Msg>>,
    asked: Option<Instant>,
    /// Passwords waiting for the engine to be off.
    pass_in: Option<Vec<crate::passwords::Login>>,
    /// Zoom chosen for each site; sites at 100% are not listed.
    zooms: std::collections::BTreeMap<String, f64>,
    exts: Vec<ext::Ext>,
    ext_pop: Option<ext::ExtPop>,
    /// The extension allowed to capture tab audio in the running engine.
    pub(super) grab: String,
    /// The running engine does not store its web cache on disk.
    pub(super) lean: bool,
    /// The running engine does not use the graphics card.
    pub(super) soft: bool,
    /// Extensions being downloaded.
    ext_busy: Option<String>,
    /// The extension list has been matched with the running engine.
    shield_pending: Option<(u64, String, crate::shield::Sites)>,
    ext_synced: bool,
    /// The ad blocker package is being unpacked; the answer tells whether its content is new.
    blocker: Option<std::thread::JoinHandle<Option<bool>>>,
    ext_asked: Option<Instant>,
    ext_tx: std::sync::mpsc::Sender<crate::crx::Msg>,
    ext_rx: std::sync::mpsc::Receiver<crate::crx::Msg>,
    tr_tx: std::sync::mpsc::Sender<(u64, String)>,
    tr_rx: std::sync::mpsc::Receiver<(u64, String)>,
    media_tx: std::sync::mpsc::Sender<MediaReply>,
    media_rx: std::sync::mpsc::Receiver<MediaReply>,
}

pub fn post(ev: Ev) {
    QUEUE.with_borrow_mut(|q| q.push_back(ev));
    let _ = unsafe { PostMessageW(Some(MAIN.get()), WM_DRAIN, WPARAM(0), LPARAM(0)) };
}

/// DPI for the interface. The size is kept for `min_dpi`.
fn scaled(dpi: i32, percent: u32) -> i32 {
    let p = percent.clamp(90, 150) as i32;
    PERCENT.set(p);
    dpi * p / 100
}

/// DPI for the smallest window: a larger interface needs more room.
pub fn min_dpi(dpi: i32) -> i32 {
    dpi * PERCENT.get().max(100) / 100
}

/// Logical minimum window size (`(width, height)` at 96 DPI): `220x160` in Work Mini Mode, `480x360` normally.
pub fn min_track_size() -> (i32, i32) {
    if MINI_FLAG.get() { (220, 160) } else { (480, 360) }
}

/// True while Work Mini Mode is active (used by `wnd_proc` to block accidental maximize).
pub fn is_mini_mode() -> bool {
    MINI_FLAG.get()
}

/// Cycle Work Mini Mode window opacity (`100% -> 85% -> 65% -> 100%`).
pub(super) fn next_mini_alpha(cur: u8) -> u8 {
    match cur {
        230..=255 => 217,
        185..=229 => 166,
        _ => 255,
    }
}

/// Auto page zoom for Work Mini Mode based on logical window width (96 DPI), keeping desktop sites
/// crisp and non-overlapping even at `220x160` without saving temporary zoom to `zoom.json`.
pub(super) fn mini_zoom_for(logical_w: i32) -> f64 {
    match logical_w {
        ..=280 => 0.55,
        281..=360 => 0.65,
        361..=460 => 0.78,
        461..=560 => 0.90,
        _ => 1.0,
    }
}

pub fn dispatch(ev: Ev) {
    QUEUE.with_borrow_mut(|q| q.push_back(ev));
    drain();
}

pub fn drain() {
    loop {
        let modals = APP.with(|a| {
            let Ok(mut a) = a.try_borrow_mut() else { return None };
            let app = a.as_mut()?;
            let ev = QUEUE.with_borrow_mut(|q| q.pop_front())?;
            app.handle(ev);
            // While quitting, messages appear as Windows dialogs because the window is about to close.
            if !app.modals.iter().any(|m| matches!(m, Modal::Destroy)) {
                app.flush_modals();
            }
            Some(std::mem::take(&mut app.modals))
        });
        let Some(modals) = modals else { return };
        for m in modals {
            run_modal(m);
        }
    }
}

pub fn key_to_cmd(vk: u16) -> Option<Cmd> {
    if VIRTUAL_KEY(vk) == VK_ESCAPE && FULL.get() {
        return Some(Cmd::Unfull);
    }
    keys::find(keys::held(vk))
}

/// Read the session once, before creating native controls. A command-line address
/// takes precedence over the restored tab, just as it does in App::start.
pub struct Startup {
    set: Settings,
    session: Option<Session>,
    url: Option<String>,
    profile: Option<engine::ProfileReads>,
    blocker: Option<std::thread::JoinHandle<Option<bool>>>,
    kicked_env: Option<(String, bool, bool)>,
}

impl Startup {
    fn opens_web(session: Option<&Session>, url: Option<&str>) -> bool {
        let restored = session.and_then(|s| s.tabs.get(s.active.min(s.tabs.len().saturating_sub(1))));
        url.or_else(|| restored.map(|t| t.url.as_str())).is_some_and(|u| !u.starts_with("madify://"))
    }

    pub fn read(dir: &std::path::Path, private: bool, url: Option<String>) -> Self {
        let mut set: Settings = load(dir, "pengaturan.json").unwrap_or_else(|| Settings { lang: lang::first(), ..Default::default() });
        set.engine = set.engine.min(ENGINES.len() - 1);
        let session = if private || !set.restore { None } else { load::<Session>(dir, "sesi.json") };
        let url = url.map(|u| store::resolve(&u, set.search_base()));
        let profile = Self::opens_web(session.as_ref(), url.as_deref()).then(|| engine::ProfileReads::start(dir));
        let sites = crate::shield::load(dir);
        let home = dir.to_path_buf();
        let blocker = Some(std::thread::spawn(move || crate::blocker::prepare(&home, &sites, private)));
        Self { set, session, url, profile, blocker, kicked_env: None }
    }

    /// Start async WebView2 environment creation as early as possible (before GDI+ and secondary UI loads)
    /// whenever the first tab opens a web URL and no custom audio-capture extension config is present.
    pub fn kick_env(&mut self, dir: &std::path::Path, private: bool) {
        if !Self::opens_web(self.session.as_ref(), self.url.as_deref()) {
            return;
        }
        if !private && dir.join("ekstensi.json").exists() {
            return; // wait for load_exts so want_grab() is exact
        }
        let used: EngineSet = load(dir, "setelan-mesin.json").unwrap_or_default();
        let want = if private || engine::running(dir) {
            used.clone()
        } else {
            EngineSet(String::new(), self.set.ram_cache, self.set.no_gpu)
        };
        if want != used {
            let _ = store::save(dir, "setelan-mesin.json", &want);
        }
        let dns = match self.set.dns {
            0 => String::new(),
            i if i < ui::DNS.len() - 1 => ui::DNS[i].2.into(),
            _ => self.set.dns_own.clone(),
        };
        if engine::create_env(dir, &dns, &want.0, want.1, want.2, self.profile.take()).is_ok() {
            self.kicked_env = Some((want.0, want.1, want.2));
        }
    }

    pub fn open(self, hwnd: HWND, edit: HWND, popup: HWND, menu: HWND, mini_bar: HWND, dir: PathBuf, private: bool, dpi: u32) {
        let mut app = App::new(hwnd, edit, popup, menu, mini_bar, dir, private, dpi, self.set, self.blocker);
        if let Some((grab, lean, soft)) = self.kicked_env {
            app.grab = grab;
            app.lean = lean;
            app.soft = soft;
            app.env_creating = true;
        }
        APP.set(Some(app));
        APP.with_borrow_mut(|a| a.as_mut().unwrap().start(self.session, self.url, self.profile));
    }
}

impl App {
    fn new(hwnd: HWND, edit: HWND, popup: HWND, menu: HWND, mini_bar: HWND, dir: PathBuf, private: bool, dpi: u32, mut set: Settings, blocker: Option<std::thread::JoinHandle<Option<bool>>>) -> Self {
        let private_wall = if private { store::private_wallpaper(&dir) } else { None };
        let private_wall_override = private_wall.is_some();
        if let Some(w) = private_wall { set.wallpaper = w; }
        set.sleep_secs = set.sleep_secs.clamp(5, 3600);
        set.burn_min = set.burn_min.clamp(1, 240);
        engine::ADBLOCK.set(set.adblock);
        engine::STILL.set(set.no_autoplay);
        engine::ASK.set(set.ask_dl);
        let marks = load(&dir, "bookmark.json").unwrap_or_else(|| {
            [("Google", "https://www.google.com/"), ("YouTube", "https://www.youtube.com/"), ("Gmail", "https://mail.google.com/")]
                .map(|(t, u)| Bookmark { url: u.into(), title: t.into(), ..Default::default() })
                .to_vec()
        });
        let tog = ui::toggles(&set).map(|b| b as u8 as f32);
        let size = scaled(dpi as i32, set.scale);
        let (ext_tx, ext_rx) = std::sync::mpsc::channel();
        let (tr_tx, tr_rx) = std::sync::mpsc::channel();
        let (media_tx, media_rx) = std::sync::mpsc::channel();
        let sys_health = crate::sysmem::SystemHealth::sample();
        let pressure_tier = crate::sysmem::PressureTier::default().update(sys_health, false);
        let mut app = Self {
            hwnd, edit, popup, private, set, marks,
            mark_dir: String::new(),
            seek_box: unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0), w!("EDIT"), None, WS_CHILD | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 0, 0, 10, 10,
                    Some(hwnd), Some(HMENU(SEEK_ID as _)), Some(HINSTANCE(GetWindowLongPtrW(hwnd, GWLP_HINSTANCE) as _)), None,
                )
                .unwrap_or_default()
            },
            seek: String::new(),
            seek_page: Page::Bookmarks,
            bar_from: (0, 0),
            mark_for: 0,
            last_row: std::cell::Cell::new((i32::MIN, 0)),
            flat: std::cell::Cell::new(false),
            walls_all: false,
            history: if private { vec![] } else { load(&dir, "riwayat.json").unwrap_or_default() },
            pass_in: None,
            zooms: load(&dir, "zoom.json").unwrap_or_default(),
            elements: elements::load_rules(&dir, private),
            dir,
            history_dirty: false,
            saved_session: None,
            private_elements: HashMap::new(),
            save_warned: false,
            env: None,
            env_creating: false,
            profile_reads: None,
            last_death: None,
            tabs: vec![],
            active: 0,
            tracker: crate::sysmem::TabTracker::default(),
            next_id: 1,
            closed: vec![],
            icons: Default::default(),
            icons_asked: Default::default(),
            history_icons_busy: false,
            history_checked: HashMap::new(),
            fav_bytes: HashMap::new(),
            groups: Vec::new(),
            modals: vec![],
            dpi: size,
            screen_dpi: dpi as i32,
            fonts: Fonts::new(size),
            dark: true,
            edit_brush: HBRUSH::default(),
            bar_ink: None,
            hits: vec![],
            mini_hits: vec![],
            hover: None,
            pressed: None,
            held: RECT::default(),
            dragged: false,
            copied: false,
            tab_w: 1,
            scroll: 0,
            typed: false,
            shown_url: (0, "\0".into()),
            edit_bounds: None,
            shown_title: None,
            sugg: vec![],
            last_typed: String::new(),
            fill: None,
            search_for: None,
            sugg_sel: -1,
            minimized: false,
            page_full: false,
            user_full: false,
            windowed: None,
            mini_bar,
            mini_mode: false,
            mini_url_open: false,
            mini_saved: None,
            mini_zoom_override: None,
            boss_hidden: false,
            boss_muted_tabs: Vec::new(),
            private_wall_override,
            wall: None,
            bar_wall: None,
            painting: None,
            mem: vec![],
            frame_pids: HashMap::new(),
            shield_retries: 0,
            sys_health,
            pressure_tier,
            minute: 99,
            content: RECT::default(),
            menu,
            pop: None,
            pop_closed: None, menu_at: None, note_asked: Vec::new(),
            anim: HashMap::new(),
            tog,
            side_hot: false,
            side_open: false,
            side_scroll: 0,
            offer_w: 0,
            side_seen: 0,
            place: None,
            is_default: false,
            spin: 0.0,
            anim_ms: 0,
            tick_ms: 5000,
            post_startup_done: false,
            section: ui::LOOK,
            scroll_max: 0,
            thumbs: vec![],
            own_thumb: None,
            doused: None,
            lava: 0,
            peek: false,
            timers: (false, false),
            dls: vec![],
            intro: None,
            account: None,
            photo: None,
            login: None,
            refresh: None,
            syncing: None,
            synced_at: 0,
            sync_hash: 0,
            sync_state: 0,
            last_sync: None,
            news: None,
            fetching: false,
            upd: None,
            asked: None,
            exts: vec![],
            ext_pop: None, grab: String::new(), lean: false, soft: false,
            ext_busy: None,
            shield_pending: None,
            ext_synced: false,
            blocker,
            ext_asked: None,
            ext_tx,
            ext_rx,
            tr_tx,
            tr_rx,
            media_tx,
            media_rx,
        };
        lang::set(app.set.lang);
        keys::set(&app.set.keys);
        app.register_boss_hotkey(false);
        engine::set_translate_cfg(&app.set.tr_lang, app.set.tr_quick);
        app.load_exts();
        app.set_edit_font();
        app.apply_mode();
        app
    }

    fn start(&mut self, session: Option<Session>, url: Option<String>, profile: Option<engine::ProfileReads>) {
        self.profile_reads = profile;
        if let Some(s) = session {
            for t in &s.tabs {
                let i = self.add_tab(&t.url, &t.title);
                self.tabs[i].pinned = t.pinned;
                self.tabs[i].group = t.group;
            }
            self.groups = s.groups;
            self.active = s.active.min(self.tabs.len().saturating_sub(1));
        }
        if let Some(u) = url {
            self.add_tab(&u, "");
            self.active = self.tabs.len() - 1;
        }
        if self.tabs.is_empty() {
            let own = self.ext_newtab().filter(|_| self.set.welcomed);
            self.add_tab(own.as_deref().unwrap_or("madify://home"), "");
        }
        // Start async WebView2 environment creation before loading secondary UI state so
        // disk reads overlap with WebView2 process boot.
        self.activate(self.active);
        if self.tabs[self.active].page != Page::Web {
            self.finish_post_startup();
        }
        if !self.private && !self.set.welcomed {
            self.intro_start();
        }
        self.sync();
        self.drive();
    }

    /// Run secondary startup I/O (downloads, bookmark icons, account, Drive sync, initial memory sample)
    /// once after the first web page loads (or immediately when starting on an internal page).
    fn finish_post_startup(&mut self) {
        if self.post_startup_done {
            return;
        }
        self.post_startup_done = true;
        self.load_dls();
        self.load_icons();
        self.load_account();
        self.load_sync();
        self.start_sync();
        self.mem = engine::memory_report(self.env.as_ref());
    }

    /// True when the entire Rust chrome is invisible (minimized, Boss-hidden, or fullscreen/mini web page with bar auto-hidden),
    /// so we can skip animation timers and GDI+ `InvalidateRect` wakeups.
    fn chrome_hidden(&self) -> bool {
        self.minimized
            || self.boss_hidden
            || ((self.full() || self.mini_mode)
                && !self.peek
                && !self.mini_url_open
                && self.intro.is_none()
                && self.tabs[self.active].shown
                && self.tabs[self.active].page == Page::Web
                && self.content.left == 0)
    }

    fn policy(&self) -> crate::sysmem::AdaptivePolicy {
        crate::sysmem::AdaptivePolicy::compute(
            self.set.eco_mode,
            self.pressure_tier,
            self.sys_health,
            self.tabs.len(),
            self.mem_total(),
            self.set.sleep_secs,
            self.set.discard_min,
        )
    }

    fn set_tick_interval(&mut self, ms: u32) {
        if self.tick_ms != ms {
            self.tick_ms = ms;
            unsafe {
                SetTimer(Some(self.hwnd), 1, ms, None);
            }
        }
    }

    fn s(&self, v: i32) -> i32 {
        v * self.dpi / 96
    }
    fn col(&self) -> Colors {
        self.bar_ink.unwrap_or_else(|| colors(self.set.accent, self.dark, self.black()))
    }
    fn black(&self) -> bool {
        self.set.mode == 3
    }
    /// Apply the dark or light theme according to the settings or Windows.
    fn apply_mode(&mut self) {
        self.dark = match self.set.mode {
            1 | 3 => true,
            2 => false,
            _ => crate::system_dark(),
        };
        unsafe {
            let brush = CreateSolidBrush(cr(self.col().field));
            let old = std::mem::replace(&mut self.edit_brush, brush);
            EDIT_COLORS.set((cr(self.col().text), cr(self.col().field), self.edit_brush));
            let _ = DeleteObject(old.into());
            engine::LOOK.set((self.dark, self.col().page));
            let c = self.col();
            crate::inspeksi::colors(self.dark, c.bar, c.text);
            crate::inspeksi::panels(self.dark, [if self.dark { c.page } else { c.field }, c.bar, c.field, c.hover, c.text, c.dim, self.ac(), self.deep()]);
            post(Ev::Inspector);
            let night = self.dark && self.set.web_dark;
            let turned = engine::NIGHT.replace(night) != night;
            for v in self.tabs.iter().filter_map(|t| t.view.as_ref()) {
                v.scheme();
                if turned {
                    v.night();
                }
            }
            self.sync_translate_cfg();
            crate::frame_mode(self.hwnd, self.dark, self.col().bar);
            crate::menu_mode(self.dark);
            for e in [self.edit, self.seek_box] {
                let _ = SetWindowTheme(e, if self.dark { w!("DarkMode_Explorer") } else { w!("Explorer") }, None);
                let _ = InvalidateRect(Some(e), None, true);
            }
        }
    }
    /// Memory of all processes, in MB.
    fn mem_total(&self) -> u64 {
        self.mem.iter().map(|m| m.priv_ws).sum::<u64>() / 1_048_576
    }
    pub(super) fn commit_total(&self) -> u64 {
        self.mem.iter().map(|m| m.commit).sum::<u64>() / 1_048_576
    }
    pub(super) fn eco_label(&self) -> &'static str {
        if !self.set.web_eco {
            return "Tắt";
        }
        match self.set.eco_mode {
            crate::sysmem::EcoMode::Performance => "Performa",
            crate::sysmem::EcoMode::Balanced => "Seimbang",
            crate::sysmem::EcoMode::Extreme => "Hemat Ekstrem",
        }
    }
    pub(super) fn tier_label(&self) -> &'static str {
        match self.pressure_tier {
            crate::sysmem::PressureTier::Abundant => "Dư RAM",
            crate::sysmem::PressureTier::Normal => "Bình thường",
            crate::sysmem::PressureTier::High => "Áp lực cao",
            crate::sysmem::PressureTier::Critical => "Thiếu RAM",
        }
    }
    pub(super) fn tab_mem_info(&self, idx: usize) -> (u64, u64, usize) {
        let Some(fid) = self.tabs.get(idx).and_then(|t| t.view.as_ref()).map(|v| v.frame_id()).filter(|&f| f != 0) else {
            return (0, 0, 0);
        };
        let Some(&pid) = self.frame_pids.get(&fid) else {
            return (0, 0, 0);
        };
        let shared = self.tabs.iter().filter(|t| {
            t.view.as_ref().map(|v| v.frame_id()).and_then(|f| self.frame_pids.get(&f).copied()) == Some(pid)
        }).count();
        self.mem.iter().find(|m| m.pid == pid).map_or((0, 0, shared), |m| (m.priv_ws, m.commit, shared))
    }
    pub(super) fn tab_resource_tag(&self, idx: usize) -> (String, u32) {
        let Some(t) = self.tabs.get(idx) else { return (String::new(), 0x808080) };
        if idx == self.active {
            return ("ĐANG XEM".into(), self.ac());
        }
        if t.page != Page::Web {
            return ("NỘI BỘ".into(), 0x7c8698);
        }
        if t.view.is_none() {
            return ("ĐÃ GIẢI PHÓNG".into(), 0x6b7280);
        }
        if let Some(reason) = t.protect_reason(&self.set.awake) {
            return (format!("BẢO VỆ · {reason}"), 0xd97706);
        }
        if t.view.as_ref().is_some_and(|v| v.suspended) {
            return ("NGỦ".into(), 0x2563eb);
        }
        let now = Instant::now();
        let policy = self.policy();
        let active_id = self.tabs[self.active].id;
        let hot = self.tracker.hot_ids(active_id, now, policy.hot_tab_count, policy.hot_freq_bonus, policy.hot_window_secs);
        let sleep = Duration::from_secs(if self.set.web_eco { policy.sleep_secs } else { self.set.sleep_secs });
        match crate::sysmem::TabTracker::classify(false, false, hot.contains(&t.id), t.seen.elapsed(), sleep) {
            crate::sysmem::TabTemp::Hot => ("HOT".into(), 0x16a34a),
            crate::sysmem::TabTemp::Warm => ("WARM".into(), 0xca8a04),
            crate::sysmem::TabTemp::Cold => ("COLD".into(), 0x64748b),
        }
    }
    pub(super) fn resource_counts(&self) -> (usize, usize, usize) {
        let now = Instant::now();
        let policy = self.policy();
        let active_id = self.tabs[self.active].id;
        let hot_ids = self.tracker.hot_ids(active_id, now, policy.hot_tab_count, policy.hot_freq_bonus, policy.hot_window_secs);
        let mut hot = 1usize;
        let mut asleep = 0usize;
        let mut prot = 0usize;
        for (i, t) in self.tabs.iter().enumerate() {
            if i == self.active { continue; }
            if t.protect_reason(&self.set.awake).is_some() {
                prot += 1;
            } else if t.view.as_ref().is_some_and(|v| v.suspended) {
                asleep += 1;
            } else if hot_ids.contains(&t.id) {
                hot += 1;
            }
        }
        (hot, asleep, prot)
    }
    /// Memory use relative to the limit, 0 to 1.
    fn heat(&self) -> f32 {
        let limit = if self.set.mem_limit == 0 { 800 } else { self.set.mem_limit };
        (self.mem_total() as f32 / limit as f32).clamp(0.0, 1.0)
    }
    /// Add a site to the list that is never put to sleep.
    fn keep_awake(&mut self, text: &str) {
        if let Some(d) = store::site_of(text) {
            if !self.set.awake.contains(&d) && self.set.awake.len() < ui::AWAKE_MAX {
                self.set.awake.push(d);
            }
        }
    }
    fn sleepable(&self) -> usize {
        self.tabs.iter().filter(|t| t.can_sleep(&self.set.awake)).count()
    }
    /// Hit test inside the floating 28px Work Mini Mode overlay bar: 1 = drag title, 3 = button or address field.
    pub fn mini_strip_at(&self, x: i32, y: i32) -> u8 {
        if !self.mini_mode || y < 0 || y >= self.s(28) {
            return 0;
        }
        if self.mini_url_open {
            let left_x = self.s(82);
            let right_x = self.client_w() - self.s(80);
            if x >= left_x && x < right_x {
                return 3;
            }
        }
        match self.mini_hits.iter().rev().find(|(r, _)| hit(r, x, y)).map(|h| h.1) {
            None => 1,
            Some(_) => 3,
        }
    }

    pub fn is_mini_url_open(&self) -> bool {
        self.mini_mode && self.mini_url_open
    }

    /// What is on the tab bar at a point: 0 = not the tab bar, 1 = empty (for moving the window), 2 = the maximize
    /// button, 3 = another button.
    pub fn strip_at(&self, x: i32, y: i32) -> u8 {
        // In full screen or Work Mini Mode (whose floating bar handles dragging), clicks go to the page.
        if self.full() || self.mini_mode || y >= self.s(if self.set.side_tabs { 48 } else { 40 }) - self.trim() {
            return 0;
        }
        match self.find(x, y) {
            None => 1,
            Some(Hit::Max) => 2,
            Some(_) => 3,
        }
    }
    fn set_edit_font(&self) {
        unsafe {
            SendMessageW(self.edit, WM_SETFONT, Some(WPARAM(self.fonts.bold.0 .0 as usize)), Some(LPARAM(1)));
            SendMessageW(self.seek_box, WM_SETFONT, Some(WPARAM(self.fonts.bold.0 .0 as usize)), Some(LPARAM(1)));
        }
    }
    fn index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }
    fn cur(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }
    fn full(&self) -> bool {
        self.page_full || self.user_full
    }
    /// The toolbar is hidden: full screen or Work Mini Mode without hovering/address entry, or during the welcome screens.
    fn bar_hidden(&self) -> bool {
        self.intro.is_some() || (self.full() || self.mini_mode) && !self.peek && !self.mini_url_open
    }
    fn chrome_h(&self) -> i32 {
        if self.bar_hidden() || self.mini_mode {
            0
        } else {
            self.base_h() + if self.bar_on() { self.s(if self.set.compact { 29 } else { 32 }) } else { 0 } + if self.news.is_some() { self.s(NOTICE) } else { 0 }
        }
    }

    /// Apply the autoplay choice to every tab, starting with the next page.
    fn sync_still(&self) {
        engine::STILL.set(self.set.no_autoplay);
        self.tabs.iter().filter_map(|t| t.view.as_ref()).for_each(|v| v.still_script());
    }

    fn sync_translate_cfg(&self) {
        engine::set_translate_cfg(&self.set.tr_lang, self.set.tr_quick);
        for v in self.tabs.iter().filter_map(|t| t.view.as_ref()) {
            v.translate_cfg();
        }
    }

    fn bar_on(&self) -> bool {
        !self.mini_mode && self.set.bookmark_bar && !self.marks.is_empty() && (!self.set.bar_home || self.tabs[self.active].page == Page::Home)
    }

    /// With vertical tabs, the toolbar moves up into the place of the tab bar.
    fn lift(&self) -> i32 {
        if self.set.side_tabs { self.s(40) } else { 0 }
    }
    /// Horizontal tab height also shifts the toolbar and the draggable title area.
    fn trim(&self) -> i32 {
        match (self.set.compact, self.set.side_tabs) {
            (compact, false) => self.s(if compact { 9 } else { 0 }) - self.s(self.set.bar_style.height_delta()),
            (compact, true) => self.s(if compact { 2 } else { 0 }),
        }
    }
    /// Top edge of the toolbar buttons.
    fn tool_y(&self) -> i32 {
        self.s(47) - self.lift() - self.trim()
    }
    /// Height of the tab bar and toolbar, without the bookmarks bar.
    fn base_h(&self) -> i32 {
        self.tool_y() + self.s(if self.set.compact { 38 } else { 41 })
    }
    /// Width of the side tab bar. In narrow windows only its icons.
    fn side_w(&self, w: i32) -> i32 {
        match self.set.side_tabs && !self.bar_hidden() && !self.mini_mode {
            false => 0,
            true if self.set.side_shut => self.s(8),
            true if self.set.side_slim || w < self.s(760) => self.s(60),
            true => self.s(224),
        }
    }

    /// The side tabs widen under the cursor: from a strip, or from their icons.
    fn side_grows(&self) -> bool {
        self.set.side_tabs && (self.set.side_shut || self.set.side_slim)
    }

    /// Open or close the widened side tabs at once.
    pub(super) fn side_show(&mut self, on: bool) {
        let _ = unsafe { KillTimer(Some(self.hwnd), 5) };
        (self.side_open, self.side_hot) = (on, on);
    }

    /// Switch between tabs on top and vertical tabs. The panel shows itself first and closes once the cursor moves
    /// elsewhere, so that it is clear where the tabs went.
    pub(super) fn side_turn(&mut self) {
        self.set.side_tabs = !self.set.side_tabs;
        self.set.side_shut = self.set.side_tabs && !self.set.side_slim;
        self.side_show(self.set.side_shut);
    }

    /// The cursor entered or left the side tabs. Delayed briefly to avoid flicker.
    fn side_hover(&mut self, on: bool) {
        let on = on && self.side_grows();
        if on != self.side_hot {
            self.side_hot = on;
            unsafe { SetTimer(Some(self.hwnd), 5, if on { 140 } else { 260 }, None) };
        }
    }

    /// Apply the screen's DPI and the chosen interface size.
    fn rescale(&mut self) {
        let old = std::mem::replace(&mut self.dpi, scaled(self.screen_dpi, self.set.scale));
        self.scroll = self.scroll * self.dpi / old.max(1); // the same rows stay in view
        self.fonts = Fonts::new(self.dpi);
        self.set_edit_font();
    }

    fn target_mini_zoom(&self, client_w: i32) -> f64 {
        let logical_w = (client_w * 96 / self.screen_dpi.max(96)).max(1);
        self.mini_zoom_override.unwrap_or_else(|| mini_zoom_for(logical_w))
    }

    /// Give the page in tab `i` the zoom chosen earlier for its site (or compact auto-zoom in Work Mini Mode).
    fn fit_zoom(&self, i: usize) {
        let t = &self.tabs[i];
        if let Some(v) = &t.view {
            let z = if self.mini_mode {
                self.target_mini_zoom(self.client_w())
            } else {
                self.zooms.get(host_of(&t.url)).copied().unwrap_or(1.0)
            };
            v.zoom_to(z);
        }
    }

    /// Remember the zoom of tab `i` for its site, and give it to other tabs of the same site.
    fn keep_zoom(&mut self, i: usize) {
        let t = &self.tabs[i];
        let Some(z) = t.view.as_ref().map(|v| v.zoom_now()).filter(|_| t.page == Page::Web && t.burn.is_none() && t.url.starts_with("http")) else { return };
        if self.mini_mode {
            let auto = mini_zoom_for((self.client_w() * 96 / self.screen_dpi.max(96)).max(1));
            self.mini_zoom_override = ((z - auto).abs() > 0.02).then_some(z);
            return;
        }
        let host = host_of(&t.url).to_string();
        let old = if (z - 1.0).abs() < 0.004 { self.zooms.remove(&host) } else { self.zooms.insert(host.clone(), z) };
        if (old.unwrap_or(1.0) - z).abs() < 0.004 {
            return;
        }
        self.save_zooms();
        for j in (0..self.tabs.len()).filter(|j| *j != i && self.tabs[*j].burn.is_none() && host_of(&self.tabs[*j].url) == host) {
            self.fit_zoom(j);
        }
    }

    fn save_zooms(&mut self) {
        if !self.private {
            Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "zoom.json", &self.zooms);
        }
    }

    /// Window position from the last session.
    pub fn saved_place(&mut self) -> Option<Place> {
        self.place = load(&self.dir, "jendela.json");
        self.place
    }
    fn save_place(&mut self) {
        if self.mini_mode {
            let mut wr = RECT::default();
            if unsafe { GetWindowRect(self.hwnd, &mut wr) }.is_ok() {
                let mp = Some(Place(wr.left, wr.top, wr.right, wr.bottom, false));
                if mp != self.set.mini_place {
                    self.set.mini_place = mp;
                    self.save_settings();
                }
            }
        }
        let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        // In full screen or Work Mini Mode, remember the normal window position rather than the compact/full frame.
        match (&self.windowed, &self.mini_saved) {
            (Some((_, w)), _) => wp = *w,
            (None, Some(w)) if self.mini_mode => wp = *w,
            _ if unsafe { GetWindowPlacement(self.hwnd, &mut wp) }.is_err() => return,
            _ => {}
        }
        let show = SHOW_WINDOW_CMD(wp.showCmd as i32);
        let big = show == SW_SHOWMAXIMIZED || show == SW_SHOWMINIMIZED && wp.flags.contains(WPF_RESTORETOMAXIMIZED);
        let r = wp.rcNormalPosition;
        let p = Some(Place(r.left, r.top, r.right, r.bottom, big));
        if p != self.place && Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "jendela.json", &p) {
            self.place = p;
        }
    }

    // ---- tabs ----

    fn add_tab(&mut self, url: &str, title: &str) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        let blank = self.ext_newtab().filter(|u| u == url).unwrap_or_default();
        let title = if blank.is_empty() { title } else { tr("Tab baru") };
        self.tabs.push(Tab::new(id, url, title, blank, self.logo(host_of(url))));
        self.tabs.len() - 1
    }

    fn activate(&mut self, i: usize) {
        let i = i.min(self.tabs.len() - 1);
        let now = Instant::now();
        if i != self.active {
            if self.typed {
                let draft = if self.filled().is_some() { self.last_typed.clone() } else { self.edit_text() };
                self.tabs[self.active].set_draft_url(&draft);
            } else {
                self.tabs[self.active].draft_url = None;
            }
        }
        let (old_id, old_shown) = {
            let old = &mut self.tabs[self.active];
            old.seen = now;
            (old.id, old.shown)
        };
        if i != self.active && old_shown {
            self.tracker.record_leave(old_id, now);
        }
        self.active = i;
        let new_id = self.tabs[i].id;
        self.tracker.record_enter(new_id, now);
        if self.tabs[i].group != 0 {
            if let Some(g) = self.groups.get_mut(self.tabs[i].group as usize - 1) {
                g.collapsed = false;
            }
        }
        self.scroll = 0;
        let restored = self.tabs[i].draft_url.clone();
        self.typed = restored.is_some();
        self.last_typed = restored.clone().unwrap_or_default();
        self.page_full = false;
        self.hide_suggest();
        if let Some(draft) = restored {
            self.set_edit(&draft);
            self.shown_url = (new_id, draft);
        }
        self.cur().seen = Instant::now();
        self.entered_page();
        self.focus_content();
    }

    fn entered_page(&mut self) {
        match self.cur().page {
            Page::Web => self.ensure_view(self.active),
            Page::Memory => {
                self.finish_post_startup();
                self.mem = engine::memory_report(self.env.as_ref());
                engine::refresh_frame_pids(self.env.as_ref());
            }
            _ => self.finish_post_startup(),
        }
    }

    fn focus_content(&mut self) {
        self.sync();
        match (self.cur().page, &self.tabs[self.active].view) {
            (Page::Web, Some(v)) => v.focus(),
            (Page::Home, _) => {
                if self.typed {
                    let end = self.edit_text().encode_utf16().count();
                    unsafe {
                        let _ = SetFocus(Some(self.edit));
                        SendMessageW(self.edit, 0x00B1 /* EM_SETSEL */, Some(WPARAM(end)), Some(LPARAM(end as isize)));
                    }
                } else {
                    self.focus_url();
                }
            }
            _ => unsafe {
                let _ = SetFocus(Some(self.hwnd));
            },
        }
    }

    fn focus_url(&mut self) {
        unsafe {
            let _ = SetFocus(Some(self.edit));
            SendMessageW(self.edit, 0x00B1 /* EM_SETSEL */, Some(WPARAM(0)), Some(LPARAM(-1)));
        }
    }

    fn ensure_view(&mut self, i: usize) {
        if self.tabs[i].view.is_some() || self.tabs[i].creating {
            return;
        }
        self.tabs[i].creating = true;
        self.tabs[i].loading = true;
        if let Some(env) = &self.env {
            if let Err(e) = engine::create_view(env, self.hwnd, self.tabs[i].id, self.private || self.tabs[i].burn.is_some()) {
                self.view_failed(i, &e);
            }
        } else if !self.env_creating {
            self.env_creating = true;
            if let Err(e) = self.start_env() {
                self.env_failed(&e);
            }
        }
    }

    /// Stop the web engine and start it again so that the DNS choice is used. Other tabs load when opened.
    fn restart_engine(&mut self) {
        if self.dl_running() {
            self.modals.push(Modal::Msg(tr("Tunggu unduhan selesai dulu, lalu coba lagi.").into()));
            return;
        }
        self.dl_guard(None);
        let pid = self.tabs.iter().find_map(|t| t.view.as_ref()).map_or(0, |v| v.process());
        for t in &mut self.tabs {
            t.view = None;
            t.downloads = 0;
            t.creating = false;
            t.shown = false;
            t.loading = false;
            t.audio = false;
        }
        self.ext_pop = None;
        self.ext_synced = false;
        self.page_full = false;
        self.env = None;
        self.env_creating = true;
        // New settings are refused while the old engine process is still alive.
        self.ext_job(move || {
            engine::wait_exit(pid, 5000);
            Some(crate::crx::Msg::EngineOff)
        });
    }

    /// Write the passwords the user chose to import, now that the engine is off.
    fn add_passwords(&mut self, list: Vec<crate::passwords::Login>) {
        // A private window shares the engine, so it may still be running.
        let msg = if engine::running(&self.dir) {
            tr("Kata sandi belum diimpor karena mesin web masih dipakai. Tutup jendela privat, lalu coba lagi.").into()
        } else if let Some(n) = crate::passwords::add(&self.dir.join("mesin").join("EBWebView"), &list) {
            format!(
                "{}\n\n{}",
                trf("{} kata sandi ditambahkan. Yang sudah ada tidak diubah.", &[&n]),
                tr("Hapus berkas CSV itu sekarang, karena siapa pun yang membukanya bisa membaca semua kata sandimu.")
            )
        } else {
            tr("Kata sandi gagal disimpan. Buka satu situs dulu, lalu coba lagi.").into()
        };
        self.modals.push(Modal::Msg(msg));
    }

    pub(super) fn engine_off(&mut self) {
        if let Some(list) = self.pass_in.take() {
            self.add_passwords(list);
        }
        if let Err(e) = self.start_env() {
            self.env_failed(&e);
        } else if !self.private && (self.grab != self.want_grab() || self.engine_differs()) {
            self.modals.push(Modal::Msg(tr("Setelan mesin web belum berlaku karena jendela privat masih terbuka. Tutup jendela privat, lalu buka ulang HYUN.").into()));
        }
    }

    /// Start the web engine. Private and normal windows share one engine, and WebView2 hangs without an error when
    /// their settings differ. So the old permissions stay in use for as long as that engine is alive.
    fn start_env(&mut self) -> windows::core::Result<()> {
        let used: EngineSet = load(&self.dir, "setelan-mesin.json").unwrap_or_default();
        let want = if self.private || engine::running(&self.dir) { used.clone() } else { EngineSet(self.want_grab(), self.set.ram_cache, self.set.no_gpu) };
        EngineSet(self.grab, self.lean, self.soft) = want.clone();
        if want != used {
            Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "setelan-mesin.json", &want);
        }
        engine::create_env(&self.dir, &self.dns_url(), &self.grab, self.lean, self.soft, self.profile_reads.take())
    }

    /// A setting that needs a new engine was changed while the old one still runs.
    pub(super) fn engine_differs(&self) -> bool {
        self.lean != self.set.ram_cache || self.soft != self.set.no_gpu
    }

    // ---- updates ----

    /// Run update work on another thread; the result arrives through WM_UPDATE.
    fn update_job(&mut self, f: impl FnOnce() -> Option<update::Msg> + Send + 'static) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.upd = Some(rx);
        let hwnd = self.hwnd.0 as isize;
        std::thread::spawn(move || {
            if let Some(m) = f() {
                let _ = tx.send(m);
                let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_UPDATE, WPARAM(0), LPARAM(0)) };
            }
        });
    }

    /// Ask for a new version shortly after opening, then every six hours.
    fn ask_update(&mut self) {
        let due = self.asked.is_none_or(|t| t.elapsed() > Duration::from_secs(6 * 3600));
        // The Store version is updated by the Microsoft Store.
        if self.private || !self.set.updates || !due || self.fetching || crate::store::package().is_some() {
            return;
        }
        self.asked = Some(Instant::now());
        if let Some((api, trusted)) = update::source() {
            self.update_job(move || update::check(&api, &trusted).map(update::Msg::News));
        }
    }

    fn upgrade(&mut self) {
        let (Some(n), false) = (self.news.clone(), self.fetching) else { return };
        if self.dl_running() {
            self.modals.push(Modal::Msg(tr("Tunggu unduhan selesai dulu, lalu coba lagi.").into()));
            return;
        }
        self.fetching = true;
        let dir = std::env::temp_dir().join("Madify-Update");
        self.update_job(move || {
            Some(match update::fetch(&n, &dir) {
                Ok(f) => update::Msg::Ready(f),
                Err(e) => update::Msg::Failed(e),
            })
        });
    }

    /// A notification from Madify itself. `file`: shown in its folder after a click.
    fn tell(&self, title: String, body: String, file: Option<PathBuf>) {
        if self.set.no_notes {
            return;
        }
        let m = crate::note::Message { from: crate::note::From::Own(file), origin: String::new(), title, body, tag: String::new(), silent: false };
        let _ = crate::note::show(self.hwnd, &self.dir, m, "", None);
    }

    /// The open site may show notifications: hear those of its background worker too.
    fn hear_notes(&self, i: usize) {
        let t = &self.tabs[i];
        let ok = !self.set.no_notes && t.burn.is_none() && crate::note::origin(&t.url).is_some_and(|o| self.set.notes.iter().any(|n| n == o));
        if let (true, Some(v)) = (ok, &t.view) {
            v.hear_workers(t.id);
        }
    }

    fn update_msg(&mut self) {
        let Some(m) = self.upd.as_ref().and_then(|r| r.try_recv().ok()) else { return };
        let fail = |e: String| Modal::Msg(format!("{}\n\n{e}", tr("Pembaruan gagal. Coba lagi nanti.")));
        match m {
            update::Msg::News(n) => {
                self.tell(trf("Madify {} sudah tersedia", &[&n.version]), tr("Klik untuk membuka Madify dan memperbarui.").into(), None);
                self.news = Some(n);
            }
            update::Msg::Ready(setup) => {
                // The installer waits for Madify to close, replaces this exe, then opens it again.
                self.fetching = false;
                let r = std::env::current_exe().and_then(|e| std::process::Command::new(setup).arg("--update").arg(e).spawn());
                match r {
                    Ok(_) => self.handle(Ev::ForceQuit),
                    Err(e) => self.modals.push(fail(e.to_string())),
                }
            }
            update::Msg::Failed(e) => {
                self.fetching = false;
                self.modals.push(fail(e));
            }
        }
    }

    fn view_failed(&mut self, i: usize, e: &windows::core::Error) {
        self.tabs[i].creating = false;
        self.tabs[i].loading = false;
        self.modals.push(Modal::Msg(format!("{}\n\n{e}", tr("Halaman tidak bisa dibuka."))));
    }

    fn env_failed(&mut self, e: &windows::core::Error) {
        self.env_creating = false;
        for t in &mut self.tabs {
            t.creating = false;
            t.loading = false;
        }
        self.modals.push(Modal::Msg(format!(
            "{}\n\n{e}",
            tr("Mesin web (WebView2 Runtime) tidak bisa dijalankan. Pastikan sudah terpasang dan disk tidak penuh.")
        )));
    }

    fn open_new(&mut self, url: &str) {
        self.open_with(url, None);
    }

    fn open_with(&mut self, url: &str, burn: Option<Instant>) {
        let i = self.add_tab(url, "");
        self.tabs[i].burn = burn;
        // Place it next to the active tab, like other browsers.
        let t = self.tabs.remove(i);
        let at = if self.tabs.is_empty() { 0 } else { self.active + 1 };
        self.tabs.insert(at, t);
        self.activate(at);
    }

    /// Links from the same tab line up in the order they were opened.
    fn open_back(&mut self, from: u64, url: &str) {
        let Some(own) = self.index(from) else { return };
        let i = self.add_tab(url, "");
        let mut t = self.tabs.remove(i);
        (t.burn, t.opener) = (self.tabs[own].burn, from);
        let mut at = own + 1;
        while self.tabs.get(at).is_some_and(|t| t.opener == from) {
            at += 1;
        }
        self.tabs.insert(at, t);
        if at <= self.active {
            self.active += 1;
        }
        self.ensure_view(at);
    }

    fn navigate(&mut self, url: &str) {
        self.typed = false;
        self.mini_url_open = false;
        self.cur().draft_url = None;
        self.hide_suggest();
        self.scroll = 0;
        if url.to_ascii_lowercase().starts_with("madify://") {
            self.cur().page = Page::from_url(url);
            self.entered_page();
        } else {
            let icon = self.logo(host_of(url));
            let t = self.cur();
            t.page = Page::Web;
            t.url = url.into();
            t.title = host_of(url).into();
            t.icon = icon;
            t.loading = true;
            t.err = None;
            match &t.view {
                Some(v) => {
                    if !v.go(url) {
                        t.loading = false;
                        self.modals.push(Modal::Msg(format!("{}\n{url}", tr("Alamat tidak valid:"))));
                    }
                }
                None => self.ensure_view(self.active),
            }
        }
        self.focus_content();
    }

    fn open_page(&mut self, p: Page) {
        let url = p.info().map_or("madify://home", |x| x.1);
        if let Some(i) = self.tabs.iter().position(|t| t.page == p) {
            self.activate(i);
        } else if self.cur().page == Page::Home && self.cur().view.is_none() && self.cur().burn.is_none() {
            self.navigate(url);
        } else {
            self.open_new(url);
        }
    }

    /// The same button closes its page again when it is showing.
    fn toggle_page(&mut self, p: Page) {
        if self.cur().page == p && self.tabs.len() > 1 {
            self.close(self.active, false);
        } else {
            self.open_page(p);
        }
    }

    fn close(&mut self, i: usize, force: bool) {
        if !force && self.dl_busy(Some(self.tabs[i].id)) {
            self.modals.push(Modal::ConfirmClose(self.tabs[i].id));
            return;
        }
        if self.tabs.len() == 1 {
            self.quit();
            return;
        }
        self.dl_guard(Some(self.tabs[i].id));
        let t = self.tabs.remove(i);
        self.tracker.remove(t.id);
        if t.page == Page::Web && t.burn.is_none() {
            self.closed.push((t.url.clone(), t.title.clone()));
            if self.closed.len() > 25 {
                self.closed.remove(0);
            }
        }
        drop(t);
        if i == self.active {
            self.active = i.min(self.tabs.len() - 1);
            self.activate(self.active);
        } else if i < self.active {
            self.active -= 1;
        }
    }

    /// The tabs before or after `id` that closing that side would close: not the pinned or downloading ones.
    pub(super) fn beside(&self, id: u64, after: bool) -> Vec<u64> {
        let Some(i) = self.index(id) else { return Vec::new() };
        let side = if after { &self.tabs[i + 1..] } else { &self.tabs[..i] };
        side.iter().filter(|t| !t.pinned && t.downloads == 0).map(|t| t.id).collect()
    }

    /// Close several tabs at once, never the active one. Tabs that are downloading stay open.
    fn shut(&mut self, ids: &[u64]) {
        let cur = self.tabs[self.active].id;
        let (gone, kept): (Vec<Tab>, Vec<Tab>) =
            std::mem::take(&mut self.tabs).into_iter().partition(|t| t.id != cur && t.downloads == 0 && ids.contains(&t.id));
        self.tabs = kept;
        for t in &gone {
            self.tracker.remove(t.id);
        }
        self.active = self.index(cur).unwrap_or(0);
        self.closed.extend(gone.iter().filter(|t| t.page == Page::Web && t.burn.is_none()).map(|t| (t.url.clone(), t.title.clone())));
        let extra = self.closed.len().saturating_sub(25);
        self.closed.drain(..extra);
    }

    /// Run a media lookup in the background; its answer arrives as `Ev::MediaMsg`.
    fn media_probe(&self, id: u64, of: String, look: impl FnOnce() -> Vec<crate::media::MediaItem> + Send + 'static) {
        let (tx, hwnd) = (self.media_tx.clone(), self.hwnd.0 as isize);
        std::thread::spawn(move || {
            let _ = tx.send((id, of, look()));
            let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_MEDIA, WPARAM(0), LPARAM(0)) };
        });
    }

    /// Open the media menu once every answer is in, if the user is still on that tab.
    fn media_ready(&mut self, id: u64) {
        let t = &self.tabs[self.active];
        if t.id == id && t.media_wait == 0 && t.page == Page::Web {
            self.modals.push(if t.media.is_empty() {
                Modal::Msg(tr("Tidak ada media yang terdeteksi di halaman ini.").into())
            } else {
                Modal::MediaMenu
            });
        }
    }

    fn quit(&mut self) {
        if self.dl_busy(None) {
            self.modals.push(Modal::ConfirmQuit);
        } else {
            self.dl_guard(None);
            self.save_all();
            self.modals.push(Modal::Destroy);
        }
    }

    // ---- storage ----

    fn store<T: serde::Serialize + ?Sized>(dir: &std::path::Path, warned: &mut bool, modals: &mut Vec<Modal>, name: &str, v: &T) -> bool {
        let ok = store::save(dir, name, v);
        if !ok && !*warned {
            *warned = true;
            modals.push(Modal::Msg(tr("Data HYUN gagal disimpan. Periksa ruang kosong di disk.").into()));
        }
        ok
    }
    fn save_settings(&mut self) {
        if !self.private {
            Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "pengaturan.json", &self.set);
        }
    }
    fn save_marks(&mut self) {
        if !self.private {
            Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "bookmark.json", &self.marks);
        }
    }
    /// Rearrange the tabs: pinned ones to the left, then grouped by color, with the rest following. Drops empty
    /// groups and renumbers the ids by order of appearance.
    fn regroup(&mut self) {
        let mut map = [0u8; 256];
        let mut newg: Vec<store::Group> = Vec::new();
        for t in &self.tabs {
            let g = t.group as usize;
            if g != 0 && map[g] == 0 {
                if let Some(info) = self.groups.get(g - 1) {
                    newg.push(info.clone());
                    map[g] = newg.len() as u8;
                }
            }
        }
        for t in &mut self.tabs {
            if t.group != 0 {
                t.group = map[t.group as usize];
            }
        }
        self.groups = newg;
    }

    fn reorder(&mut self) {
        self.regroup();
        let aid = self.tabs[self.active].id;
        let mut order: Vec<usize> = (0..self.tabs.len()).collect();
        // A group gathers where its first tab is; tabs without a group keep their order.
        let first = |g: u8| self.tabs.iter().position(|t| t.group == g).unwrap_or(0);
        order.sort_by_key(|&i| (!self.tabs[i].pinned, if self.tabs[i].group == 0 { i } else { first(self.tabs[i].group) }));
        if order.iter().enumerate().all(|(n, &i)| n == i) {
            return;
        }
        let mut old: Vec<Option<Tab>> = self.tabs.drain(..).map(Some).collect();
        self.tabs = order.into_iter().map(|i| old[i].take().unwrap()).collect();
        self.active = self.index(aid).unwrap_or(0);
    }

    fn save_all(&mut self) {
        if self.private {
            return;
        }
        self.save_place();
        if self.history_dirty {
            self.history_dirty =
                !Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "riwayat.json", &self.history);
        }
        // Ember tabs are never written to disk.
        let active = self.tabs[..self.active].iter().filter(|t| t.burn.is_none()).count();
        let tabs = self.tabs.iter().filter(|t| t.burn.is_none());
        // Unchanged sessions are common on the five-second maintenance tick. Compare
        // borrowed strings, avoiding a clone and a full JSON serialization every time.
        if let Some(saved) = &self.saved_session {
            let mut old = saved.tabs.iter();
            if active == saved.active && saved.groups == self.groups
                && tabs.clone().all(|t| old.next().is_some_and(|s| t.matches_saved(s))) && old.next().is_none() {
                return;
            }
        }
        let s = Session {
            tabs: tabs
                .map(|t| store::SavedTab {
                    url: t.session_url().to_owned(),
                    title: t.title.clone(),
                    pinned: t.pinned,
                    group: t.group,
                })
                .collect(),
            active,
            groups: self.groups.clone(),
        };
        if Self::store(&self.dir, &mut self.save_warned, &mut self.modals, "sesi.json", &s) {
            self.saved_session = Some(s);
        }
    }

    /// Fetch missing or outdated bookmark logos from their sites.
    pub(super) fn load_icons(&mut self) {
        if self.private {
            return;
        }
        self.icons.get_mut().retain(|_, v| v.is_some()); // the saved files may have changed
        let mut want: Vec<String> = Vec::new();
        for b in self.marks.iter().filter(|b| b.url.starts_with("http")) {
            let host = host_of(&b.url);
            if !self.icons_asked.contains(host) {
                self.icons_asked.insert(host.to_string());
                want.push(b.url.clone());
            }
        }
        if want.is_empty() {
            return;
        }
        let (dir, tx, hwnd) = (self.dir.clone(), self.ext_tx.clone(), self.hwnd.0 as isize);
        let next = std::sync::Arc::new((want, std::sync::atomic::AtomicUsize::new(0)));
        for _ in 0..next.0.len().min(3) {
            let (dir, tx, next) = (dir.clone(), tx.clone(), next.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(1)); // the first page goes first
                while let Some(url) = next.0.get(next.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    // Thousands of bookmarks are thousands of files, so their age is not checked on the window's thread.
                    if icon::stale(&dir, host_of(url)) && icon::fetch(&dir, url) && tx.send(crate::crx::Msg::Icon(host_of(url).to_string())).is_ok() {
                        let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_EXT, WPARAM(0), LPARAM(0)) };
                    }
                }
            });
        }
    }

    /// The saved logo of a site. Only the ones on screen are read, so thousands of bookmarks cost nothing.
    pub(super) fn logo(&self, host: &str) -> Option<Rc<Image>> {
        let mut all = self.icons.borrow_mut();
        if let Some(v) = all.get(host) {
            return v.clone();
        }
        if self.private || host.is_empty() {
            return None;
        }
        if all.len() >= 500 {
            all.clear();
        }
        let img = std::fs::read(store::icon_file(&self.dir, host)).ok().and_then(|b| Image::from_bytes(&b)).map(Rc::new);
        all.insert(host.to_string(), img.clone());
        img
    }

    fn load_history_icons(&mut self, hosts: Vec<String>) {
        if self.private || self.history_icons_busy || hosts.is_empty() { return; }
        self.history_icons_busy = true;
        if self.history_checked.len() >= 500 { self.history_checked.clear(); }
        for host in &hosts {
            self.history_checked.insert(host.clone(), Instant::now());
        }
        let (dir, tx, hwnd) = (self.dir.clone(), self.ext_tx.clone(), self.hwnd.0 as isize);
        std::thread::spawn(move || {
            let icons = icon::history(&dir, &hosts);
            if tx.send(crate::crx::Msg::HistoryIcons(icons)).is_ok() {
                let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_EXT, WPARAM(0), LPARAM(0)) };
            }
        });
    }

    fn visit(&mut self, i: usize) {
        let t = &self.tabs[i];
        if self.private || t.burn.is_some() || !t.url.starts_with("http") {
            return;
        }
        if self.history.last().is_some_and(|v| v.url == t.url) {
            return;
        }
        self.history.push(Visit { url: t.url.clone(), title: t.title.clone(), time: now() });
        if self.history.len() > HISTORY_MAX {
            let n = self.history.len() - HISTORY_MAX;
            self.history.drain(..n);
        }
        self.history_dirty = true;
    }

    // ---- events ----

    fn set_site_mode(&mut self, id: u64, host: String, mode: crate::shield::Mode) {
        use crate::shield;
        let tab = &self.tabs[self.active];
        if !self.set.adblock || tab.id != id || self.shield_pending.is_some() { return; }
        let Some(view) = &tab.view else { return };
        if shield::host(&view.source()) != Some(&host) || shield::mode(&tab.url) == mode { return; }
        let prev = shield::current();
        let mut sites = prev.clone();
        if mode == shield::Mode::Full { sites.remove(&host); } else { sites.insert(host.clone(), mode); }
        let reload = if self.private { Some(false) } else {
            crate::blocker::home().and_then(|dir| shield::configure(dir, &sites))
        };
        if reload.is_none() || (!self.private && !store::save(&self.dir, shield::FILE, &sites)) {
            if let Some(dir) = crate::blocker::home() { shield::configure(dir, &prev); }
            self.modals.push(Modal::Msg(tr("Gagal mengubah pelindung situs").into()));
            return;
        }
        self.shield_pending = Some((id, host, prev));
        shield::install(sites);
        for tab in &self.tabs {
            if let Some(v) = &tab.view { v.shield_script(); }
        }
        if let (Some(true), Some(dir)) = (reload, crate::blocker::home()) {
            view.refresh_shield(dir, None);
        } else {
            post(Ev::ShieldReady(true));
        }
    }

    fn shield_ready(&mut self, ok: bool) {
        let Some((id, host, prev)) = self.shield_pending.take() else { return };
        if !ok {
            if let Some(dir) = crate::blocker::home() { crate::shield::configure(dir, &prev); }
            store::save(&self.dir, crate::shield::FILE, &prev);
            crate::shield::install(prev);
            for tab in &self.tabs {
                if let Some(v) = &tab.view { v.shield_script(); }
            }
            self.modals.push(Modal::Msg(tr("Gagal mengubah pelindung situs").into()));
            return;
        }
        // Do not reload other tabs: the user may have unsaved work in them.
        if let Some(v) = self.index(id).and_then(|i| self.tabs[i].view.as_ref()) {
            if crate::shield::host(&v.source()) == Some(&host) { v.reload(); }
        }
    }

    fn handle(&mut self, ev: Ev) {
        let mut paint = true;
        // Painting hover feedback and updating navigation buttons do not
        // change WebView bounds or the memory state of background tabs.
        let mut layout = !matches!(ev, Ev::Anim | Ev::MouseLeave | Ev::Moved | Ev::Nav(..) | Ev::Inspector | Ev::Dom(_));
        match ev {
            Ev::EnvReady(Ok(env)) => {
                crate::prof("env_ready");
                self.env_creating = false;
                self.env = Some(env);
                for i in 0..self.tabs.len() {
                    if std::mem::take(&mut self.tabs[i].creating) {
                        self.ensure_view(i);
                    }
                }
            }
            Ev::EnvReady(Err(e)) => self.env_failed(&e),
            Ev::ViewReady(id, r) => self.view_ready(id, r),
            Ev::EngineDied => {
                if self.env.take().is_some() {
                    self.ext_pop = None;
                    self.ext_synced = false;
                    for t in &mut self.tabs {
                        t.view = None;
                        t.creating = false;
                        t.shown = false;
                        t.loading = false;
                        t.downloads = 0;
                        t.audio = false;
                        t.translated = false;
                        t.translating = false;
                    }
                    self.page_full = false;
                    let again = self.last_death.is_some_and(|d| d.elapsed() < Duration::from_secs(20));
                    self.last_death = Some(Instant::now());
                    if again {
                        self.cur().page = Page::Home;
                        self.modals.push(Modal::Msg(tr("Mesin web berhenti berulang kali. Tab dikembalikan ke home page.").into()));
                    } else {
                        self.entered_page();
                    }
                }
            }
            Ev::Title(id, t) => {
                if let Some(i) = self.index(id) {
                    let tab = &mut self.tabs[i];
                    if tab.burn.is_none() {
                        if let Some(v) = self.history.iter_mut().rev().take(20).find(|v| v.url == tab.url) {
                            if v.title != t {
                                v.title.clone_from(&t);
                                self.history_dirty = true;
                            }
                        }
                    }
                    tab.title = t;
                }
            }
            Ev::Source(id, url, new_doc) => {
                if let Some(i) = self.index(id) {
                    let moved = host_of(&url) != host_of(&self.tabs[i].url);
                    if moved {
                        self.tabs[i].icon = self.logo(host_of(&url));
                    }
                    // Sites such as YouTube change pages without reloading.
                    let t = &mut self.tabs[i];
                    if !new_doc && t.tidy == 0 && url != t.url && t.tidied.is_none_or(|a| a.elapsed() > Duration::from_secs(60)) {
                        t.tidy = 3;
                    }
                    if new_doc {
                        t.clear_protect();
                        if url != t.url {
                            t.draft_url = None;
                        }
                    }
                    self.tabs[i].url = url;
                    if moved || new_doc {
                        self.hear_notes(i);
                    }
                    // Ember tabs keep whatever was set until they move to another site.
                    if moved || new_doc && self.tabs[i].burn.is_none() {
                        self.tabs[i].zoom_due = new_doc;
                        self.fit_zoom(i);
                    }
                    if !new_doc {
                        self.visit(i);
                    }
                }
            }
            Ev::HeapCleaned(id, started) => {
                let quiet = crate::shell::idle_ms() >= 700 || unsafe { GetForegroundWindow() } != self.hwnd;
                let now = Instant::now();
                let mut armed = false;
                let policy = self.policy();
                let active_id = self.tabs[self.active].id;
                let hot = self.tracker.hot_ids(active_id, now, policy.hot_tab_count, policy.hot_freq_bonus, policy.hot_window_secs);
                if let Some(i) = self.index(id) {
                    let t = &mut self.tabs[i];
                    t.tidying = None;
                    if i == self.active {
                        let prev = t.eco_since;
                        t.after_collection(&self.set, started, now, quiet);
                        armed = t.eco_since != prev && t.eco_since.is_some();
                    } else if policy.bg_low_before_suspend && !t.shown && t.tidied == Some(started) && t.can_suspend(&self.set.awake) && !hot.contains(&t.id) {
                        // Only set LOW on unsuspended background tabs under High/Critical pressure or Extreme mode;
                        // under Abundant/Normal RAM, wait for TrySuspend to freeze JS timers first to avoid soft-fault churn.
                        if let Some(v) = &mut t.view {
                            if !v.suspended {
                                v.set_low_memory(true);
                                self.tracker.mark_trimmed(t.id, now);
                            }
                        }
                    }
                }
                if armed { self.arm_eco_timer(2100); }
                paint = false;
            }
            Ev::Loading(id) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].loading = true;
                    self.tabs[i].trim_pending = false;
                    self.tabs[i].video_floor_mb = None;
                    self.tabs[i].video_trims = 0;
                    self.tabs[i].tidy = 0;
                    self.tabs[i].tidying = None;
                    self.tabs[i].eco_since = None;
                    self.tabs[i].err = None;
                    self.tabs[i].pip = false;
                    self.tabs[i].readable = false;
                    self.tabs[i].clear_protect();
                    self.tabs[i].forget_media();
                }
            }
            Ev::ShieldFirst(id, ok) => {
                crate::prof(if ok { "shield_first_ok" } else { "shield_first_fail" });
                if !ok && self.shield_retries < 1 {
                    if let (Some(dir), Some(v)) = (crate::blocker::home(), self.index(id).and_then(|i| self.tabs[i].view.as_ref())) {
                        self.shield_retries += 1;
                        v.refresh_shield(dir, Some(id));
                        return;
                    }
                }
                if !ok {
                    engine::DNR_FALLBACK.set(true);
                    for t in &self.tabs {
                        if let Some(v) = &t.view {
                            v.arm_fallback_filter();
                        }
                    }
                    self.modals.push(Modal::Msg(
                        "Bộ lọc quảng cáo DNR chưa thể khởi tạo sau khi thử lại; HYUN đã bật bộ lọc tên miền dự phòng đầy đủ (hosts.txt).".into(),
                    ));
                } else {
                    engine::DNR_FALLBACK.set(false);
                    self.shield_retries = 0;
                    for t in &self.tabs {
                        if let Some(v) = &t.view {
                            v.disarm_fallback_filter();
                        }
                    }
                }
            }
            Ev::FramePids(map) => {
                self.frame_pids = map;
                if crate::prof_enabled() {
                    let mut parts = Vec::new();
                    for i in 0..self.tabs.len() {
                        if let Some(v) = &self.tabs[i].view {
                            let fid = v.frame_id();
                            let pid = self.frame_pids.get(&fid).copied().unwrap_or(0);
                            let (ws, commit, shared) = self.tab_mem_info(i);
                            parts.push(format!(
                                "t{i}:fid={fid}:pid={pid}:ws={:.2}:cm={:.2}:sh={shared}",
                                ws as f64 / 1_048_576.0,
                                commit as f64 / 1_048_576.0
                            ));
                        }
                    }
                    crate::prof(&format!("frame_pids n={} [{}]", self.frame_pids.len(), parts.join(",")));
                }
                paint = self.tabs[self.active].page == Page::Memory;
            }
            Ev::First(id) => {
                if let Some(t) = self.index(id).map(|i| &self.tabs[i]) {
                    if let Some(v) = &t.view {
                        v.go(&t.url);
                    }
                }
            }
            Ev::Loaded(engine::POP_ID, ..) => self.ext_loaded(),
            Ev::Loaded(id, ok, code) => {
                crate::prof("loaded");
                if !self.post_startup_done {
                    post(Ev::PostStartup);
                }
                if let Some(i) = self.index(id) {
                    self.tabs[i].loading = false;
                    self.tabs[i].zoom_due = false;
                    self.tabs[i].err = if ok { None } else { engine::why_failed(code) };
                    if ok {
                        let fast = self.tabs[i].shown && self.tabs[i].eco_allowed(&self.set);
                        let bg_tidy = !self.tabs[i].shown && self.set.web_eco && self.policy().bg_tidy_enabled;
                        self.tabs[i].tidy = if fast { 1 } else if bg_tidy || !self.set.web_eco { 2 } else { 0 };
                        if fast { self.arm_eco_timer(3000); }
                        self.visit(i);
                        if let Some(v) = self.tabs[i].view.as_ref().filter(|_| self.tabs[i].url.starts_with("http")) {
                            if matches!(crate::note::origin(&self.tabs[i].url),
                                Some("https://www.youtube.com" | "https://youtube.com" | "https://m.youtube.com")) {
                                v.run_element_script(include_str!("../assets/youtube-retry.js"), None);
                            }
                            v.ask_readable(id);
                        }
                    }
                }
            }
            Ev::Nav(id, b, f) => {
                let Some(i) = self.index(id) else { return };
                let t = &mut self.tabs[i];
                if (t.back, t.fwd) == (b, f) { return; }
                (t.back, t.fwd) = (b, f);
                if i != self.active { return; }
            }
            Ev::Favicon(id, img, bytes) => {
                if let Some(i) = self.index(id) {
                    let host = host_of(&self.tabs[i].url).to_string();
                    let img = img.map(Rc::new);
                    let marked = self.marks.iter().any(|b| host_of(&b.url) == host);
                    // A sharper bookmark logo is not replaced by the small one from the page.
                    let sharper = marked && matches!((self.logo(&host), &img), (Some(a), Some(b)) if a.size().0 > b.size().0);
                    if let Some(m) = &img {
                        if !sharper {
                            let all = self.icons.get_mut();
                            if all.len() >= 500 {
                                all.clear();
                            }
                            all.insert(host.clone(), Some(m.clone()));
                        }
                    }
                    // Save the site's logo so that bookmarks keep it after Madify is reopened.
                    if !self.private && !bytes.is_empty() {
                        if marked && !sharper {
                            let _ = std::fs::write(store::icon_file(&self.dir, &host), &bytes);
                        }
                        if self.fav_bytes.len() > 60 {
                            self.fav_bytes.clear();
                        }
                        self.fav_bytes.insert(host, bytes);
                    }
                    self.tabs[i].icon = img;
                }
            }
            Ev::SiteMode(id, host, mode) => self.set_site_mode(id, host, mode),
            Ev::ShieldReady(ok) => self.shield_ready(ok),
            Ev::ListenReady(id, ok) => {
                if let Some(v) = self.index(id).and_then(|i| self.tabs[i].view.as_mut()) {
                    if v.listen == engine::Listen::Installing {
                        v.listen = if ok { engine::Listen::Off } else { engine::Listen::Fresh };
                        if ok { v.toggle_listen(id); }
                    }
                }
            }
            Ev::ListenStatus(id, status) => {
                if let Some(v) = self.index(id).and_then(|i| self.tabs[i].view.as_mut()) {
                    if !matches!(v.listen, engine::Listen::Fresh | engine::Listen::Installing) {
                        v.listen = status;
                    }
                }
            }
            Ev::Audio(id, on) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].audio = on;
                    self.tabs[i].seen = Instant::now();
                }
            }
            Ev::Protect(id, mask, frame) => {
                if let Some(i) = self.index(id) {
                    let p = crate::sysmem::TabProtect::from_mask(mask);
                    self.tabs[i].apply_protect(p, frame);
                }
                paint = false;
            }
            Ev::Suspended(id, ok) => {
                if let Some(i) = self.index(id) {
                    let t = &mut self.tabs[i];
                    let keep_awake = t.shown || !t.can_suspend(&self.set.awake);
                    if let Some(v) = &mut t.view {
                        v.suspending = false;
                        if ok {
                            if keep_awake {
                                v.resume_if_needed();
                            } else {
                                v.suspended = true;
                                // Scripts are now frozen by TrySuspend: safe to release working set with zero re-fault churn.
                                if self.set.web_eco {
                                    v.set_low_memory(true);
                                }
                            }
                        }
                    }
                }
                paint = self.tabs[self.active].page == Page::Memory;
            }
            Ev::EcoMode(mode) => {
                self.set.web_eco = true;
                self.set.eco_mode = mode;
                self.save_settings();
            }
            Ev::PostStartup => {
                self.finish_post_startup();
                paint = false;
            }
            Ev::Download(id, d) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].downloads = (self.tabs[i].downloads + d).max(0);
                }
                self.dl_poll();
            }
            Ev::PageFullscreen(id, on) => {
                if self.mini_mode && on {
                    if let Some(v) = self.index(id).and_then(|i| self.tabs[i].view.as_ref()) {
                        v.exit_fullscreen();
                    }
                    paint = false;
                } else if self.tabs[self.active].id == id {
                    self.page_full = on;
                }
            }
            Ev::OpenTab(id, u) => {
                // Links from an Ember tab stay in one, with the same time left.
                let burn = self.index(id).and_then(|i| self.tabs[i].burn);
                self.open_with(&u, burn);
            }
            Ev::OpenBack(id, u) => self.open_back(id, &u),
            Ev::Search(id, t) => {
                let u = store::search(&t, self.set.search_base());
                self.handle(Ev::OpenTab(id, u));
            }
            Ev::TrText(id, t, at) => {
                if let Some(v) = self.index(id).and_then(|i| self.tabs[i].view.as_ref()) {
                    v.focus();
                    v.translate_text(&t, at);
                }
            }
            Ev::SearchEdit(i) => {
                if let Some(u) = self.set.searches.get(i).cloned() {
                    self.search_for = Some(i);
                    self.open_name(ui::SEARCH_NEW, &u);
                }
            }
            Ev::Readable(id, yes) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].readable = yes && self.tabs[i].page == Page::Web;
                }
            }
            Ev::UrlCom => match store::dotcom(&if self.filled().is_some() { self.last_typed.clone() } else { self.edit_text() }) {
                Some(u) => self.navigate(&u),
                None => self.handle(Ev::UrlEnter),
            },
            Ev::MarkRename(i) => {
                if let Some(t) = self.marks.get(i).map(|m| m.title.clone()) {
                    self.mark_for = i;
                    self.open_name(ui::MARK_NAME, &t);
                }
            }
            Ev::CloseTab(engine::POP_ID) => self.ext_pop = None,
            Ev::CloseTab(id) => {
                if let Some(i) = self.index(id) {
                    self.close(i, false);
                }
            }
            Ev::ForceClose(id) => {
                if let Some(i) = self.index(id) {
                    self.close(i, true);
                }
            }
            Ev::CloseOthers(id) => {
                if let Some(i) = self.index(id) {
                    self.activate(i);
                    let gone: Vec<u64> = self.tabs.iter().map(|t| t.id).filter(|t| *t != id).collect();
                    self.shut(&gone);
                }
            }
            Ev::PageMenu(id, mut m) => {
                // Without this tab in front the menu has no place; dropping it tells the engine.
                if self.tabs[self.active].id == id && self.tabs[self.active].page == Page::Web {
                    (m.at.x, m.at.y) = (m.at.x + self.content.left, m.at.y + self.content.top);
                    let _ = unsafe { ClientToScreen(self.hwnd, &mut m.at) };
                    self.modals.push(Modal::PageMenu(id, m));
                }
            }
            Ev::NoteAsk(id, ask, url, clicked) => {
                let t = &self.tabs[self.active];
                let private = t.burn.is_some() || self.private;
                if let (true, false, false, Some(o)) = (t.id == id, private, self.set.no_notes, crate::note::origin(&url)) {
                    // A site that asks by itself, without a click, gets one question until Madify is closed.
                    let first = !self.note_asked.iter().any(|a| a == o);
                    if first {
                        self.note_asked.push(o.into());
                    }
                    if first || clicked {
                        self.modals.push(Modal::AskNotes(ask, o.into()));
                    }
                }
            }
            Ev::NoteAllow(ask, origin) => {
                ask.allow();
                // A sleeping tab receives no messages.
                self.keep_awake(&origin);
                if !self.set.notes.contains(&origin) {
                    self.set.notes.push(origin);
                }
                self.save_settings();
                self.hear_notes(self.active);
                if crate::note::off(&self.dir) {
                    self.modals.push(Modal::NotesOff);
                }
            }
            Ev::WinNotes => {
                let _ = std::process::Command::new("explorer.exe").arg("ms-settings:notifications").spawn();
            }
            Ev::NoteForget(origin) => {
                if let Some(v) = self.tabs.iter().find_map(|t| t.view.as_ref().filter(|_| t.burn.is_none())) {
                    v.forget_notes(&origin);
                }
                self.set.notes.retain(|o| *o != origin);
                self.set.awake.retain(|d| !store::on_site(std::slice::from_ref(d), &origin));
                self.save_settings();
            }
            Ev::Note(m) => {
                paint = false;
                if !self.set.no_notes && self.set.notes.contains(&m.origin) {
                    let host = host_of(&m.origin).to_string();
                    let icon = Some(store::icon_file(&self.dir, &host)).filter(|p| p.exists());
                    let _ = crate::note::show(self.hwnd, &self.dir, m, &host, icon.as_deref());
                }
            }
            Ev::NoteAnswer(n, clicked) => {
                let goal = crate::note::answer(n, clicked);
                if let Some(crate::note::Goal::File(f)) = &goal {
                    show_file(f);
                } else if let Some(goal) = goal {
                    unsafe {
                        if IsIconic(self.hwnd).as_bool() {
                            let _ = ShowWindow(self.hwnd, SW_RESTORE);
                        }
                        let _ = SetForegroundWindow(self.hwnd);
                    }
                    if let crate::note::Goal::Tab(id) = goal {
                        if let Some(i) = self.index(id) {
                            self.activate(i);
                        }
                    }
                }
            }
            Ev::Inspector => {
                paint = false;
                // Any page can reach the DevTools windows of the same web engine.
                if let Some(v) = self.tabs[self.active].view.as_ref().or_else(|| self.tabs.iter().find_map(|t| t.view.as_ref())) {
                    v.dress_tools();
                }
            }
            Ev::ApplyElements(id) => {
                if let Some(i) = self.index(id) {
                    self.apply_elements(i);
                }
                return;
            }
            Ev::PickElement(id, o, at) => self.pick_element(id, o, at),
            Ev::EditElements(id, o, action) => self.edit_elements(id, o, action),
            Ev::PageMore(m) => self.modals.push(Modal::PageMenu(0, m)),
            Ev::PagePick(ask, pick) => {
                // Paste and the like go to the box that had the focus before the menu took it.
                if let Some(v) = &self.tabs[self.active].view {
                    v.focus();
                }
                ask.pick(pick);
            }
            Ev::CloseSide(id, after) => {
                let gone = self.beside(id, after);
                if gone.contains(&self.tabs[self.active].id) {
                    if let Some(i) = self.index(id) {
                        self.activate(i);
                    }
                }
                self.shut(&gone);
            }
            Ev::Duplicate(id) => {
                if let Some(i) = self.index(id) {
                    let t = &self.tabs[i];
                    let u = t.page.info().map_or(t.url.clone(), |p| p.1.into());
                    let burn = t.burn;
                    self.open_with(&u, burn);
                }
            }
            Ev::Mute(id) => {
                if let Some(i) = self.index(id) {
                    let t = &mut self.tabs[i];
                    t.muted = !t.muted;
                    if let Some(v) = &t.view {
                        v.mute(t.muted);
                    }
                }
            }
            Ev::GroupMenu(id) => {
                if self.index(id).is_some() {
                    self.modals.push(Modal::GroupMenu(id));
                }
            }
            Ev::Pin(id) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].pinned = !self.tabs[i].pinned;
                    if self.tabs[i].pinned {
                        self.tabs[i].group = 0;
                    }
                    self.reorder();
                    self.save_all();
                }
            }
            Ev::Group(id, g) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].group = if self.tabs[i].group == g { 0 } else { g };
                    if self.tabs[i].group != 0 {
                        self.tabs[i].pinned = false;
                    }
                    self.reorder();
                    self.save_all();
                }
            }
            Ev::NewGroup(id) => {
                if let Some(i) = self.index(id) {
                    let color = (self.groups.len() % 6) as u8 + 1;
                    let name = trf("Grup {}", &[&(self.groups.len() + 1)]);
                    self.groups.push(store::Group { color, name, collapsed: false });
                    self.tabs[i].group = self.groups.len() as u8;
                    self.tabs[i].pinned = false;
                    self.reorder();
                    self.save_all();
                }
            }
            Ev::Recolor(g, c) => {
                if let Some(info) = self.groups.get_mut(g as usize - 1) {
                    info.color = c;
                    self.save_all();
                }
            }
            Ev::Collapse(g) => {
                let collapsing = self.groups.get(g as usize - 1).is_some_and(|i| !i.collapsed);
                if collapsing && self.tabs[self.active].group == g {
                    match (0..self.tabs.len()).find(|&j| self.tabs[j].group != g) {
                        Some(j) => self.activate(j),
                        None => return,
                    }
                }
                if let Some(info) = self.groups.get_mut(g as usize - 1) {
                    info.collapsed = collapsing;
                    self.save_all();
                }
            }
            Ev::RenameGroup(g) => self.open_rename(g),
            Ev::ProfileMenu => self.modals.push(Modal::ProfileMenu),
            Ev::SwitchProfile(name) => self.switch_profile(&name),
            Ev::NewProfile => self.open_new_profile(),
            Ev::OpenMark(u) => self.navigate(&u),
            Ev::MarkDir(f) => {
                self.mark_dir = f;
                self.clear_seek();
                self.scroll = 0;
                self.open_page(Page::Bookmarks);
            }
            Ev::MoveMenu(i) => self.modals.push(Modal::MoveMenu(i)),
            Ev::MoveMark(i, f) => {
                if self.marks.get(i).is_some_and(|m| m.folder != f) {
                    store::move_mark(&mut self.marks, i, f);
                    self.save_marks();
                }
            }
            Ev::FolderNew(i) => {
                self.mark_for = i;
                self.open_name(ui::FOLDER_NEW, "");
            }
            Ev::FolderRename(i) => {
                if let Some(f) = self.marks.get(i).map(|m| m.folder.clone()) {
                    self.mark_for = i;
                    self.open_name(ui::FOLDER_NAME, &f);
                }
            }
            Ev::FolderOpen(f) => {
                // Limited so that a large folder does not open hundreds of tabs at once.
                let l: Vec<String> = self.marks.iter().filter(|m| m.folder == f).take(20).map(|m| m.url.clone()).collect();
                l.iter().for_each(|u| self.open_new(u));
            }
            Ev::FolderFree(f) => {
                self.marks.iter_mut().filter(|m| m.folder == f).for_each(|m| m.folder.clear());
                self.save_marks();
            }
            Ev::FolderAsk(f) => self.modals.push(Modal::AskFolder(f)),
            Ev::FolderDel(f) => {
                self.marks.retain(|m| m.folder != f);
                self.save_marks();
            }
            Ev::DelBookmark(i) => {
                if i < self.marks.len() {
                    self.marks.remove(i);
                    self.save_marks();
                }
            }
            Ev::DelHistory(i) => {
                let n = self.history.len();
                if i < n {
                    self.history.remove(n - 1 - i);
                    self.history_dirty = true;
                    self.save_all();
                }
            }
            Ev::Wallpaper(w) => {
                if self.private && !store::save_private_wallpaper(&self.dir, Some(&w)) {
                    self.modals.push(Modal::Msg(tr("Wallpaper gagal disimpan.").into()));
                } else {
                    self.apply_wallpaper(w, self.private);
                }
            }
            Ev::UseRegularWallpaper => {
                if self.private {
                    if store::save_private_wallpaper(&self.dir, None) {
                        let regular = load::<Settings>(&self.dir, "pengaturan.json").unwrap_or_default();
                        self.apply_wallpaper(regular.wallpaper, false);
                    } else {
                        self.modals.push(Modal::Msg(tr("Wallpaper gagal disimpan.").into()));
                    }
                }
            }
            Ev::PickedImage(p) => self.use_image(p),
            Ev::ClearHistory => {
                self.history.clear();
                self.history_checked.clear();
                self.history_dirty = true;
                // The zoom list names sites too.
                if !std::mem::take(&mut self.zooms).is_empty() {
                    self.save_zooms();
                }
                self.closed.clear();
                self.scroll = 0;
                self.save_all();
            }
            Ev::ClearData => match self.tabs.iter().filter(|t| t.burn.is_none()).find_map(|t| t.view.as_ref()) {
                Some(v) => {
                    v.clear_data();
                    self.modals.push(Modal::Msg(tr("Cookie, cache, dan data situs dihapus.").into()));
                }
                None => self.modals.push(Modal::Msg(tr("Buka satu situs dulu, lalu coba lagi. Mesin web sedang tidak menyala.").into())),
            },
            Ev::Cmd(c) => self.command(c),
            Ev::Go(t) => {
                let u = store::resolve(&t, self.set.search_base());
                self.open_new(&u);
            }
            Ev::Size(min) => {
                self.minimized = min;
                if min && !self.asking() {
                    self.close_pop();
                }
                self.cur().seen = Instant::now();
                self.hide_suggest();
                // The window was minimized: nothing is visible, so put the tabs to sleep at once and release their
                // memory, which keeps Madify light while working in other applications. sync() first so that the
                // view is hidden (required by TrySuspend), only then suspend.
                if min {
                    self.sync();
                    self.sleep_all_now();
                    let urgent = self.dl_running() || self.tabs.iter().any(|t| t.burn.is_some());
                    self.set_tick_interval(if urgent { 5000 } else { 15000 });
                } else {
                    self.set_tick_interval(5000);
                    self.ext_msg(); // installations that finished while the window was minimized
                }
            }
            Ev::Moved => {
                self.hide_suggest();
                if self.mini_mode && (self.peek || self.mini_url_open) {
                    self.sync_mini_bar();
                }
                if let Some(v) = &self.cur().view {
                    v.moved();
                }
                paint = false;
            }
            Ev::Dpi(d) => {
                self.screen_dpi = d as i32;
                self.rescale();
            }
            Ev::Focus => {
                // The user may have just returned from Windows settings.
                self.is_default = crate::shell::is_default();
                if self.cur().page == Page::Web && !self.minimized {
                    if let Some(v) = &self.cur().view {
                        v.focus();
                    }
                }
                paint = false;
            }
            Ev::Save => self.save_all(),
            Ev::Tick => {
                self.finish_post_startup();
                self.ask_update();
                self.refresh_exts();
                paint = self.tick() && !self.chrome_hidden();
            }
            Ev::EcoTick => {
                self.disarm_eco_timer();
                self.run_eco_tick();
                paint = false;
            }
            Ev::Update => self.update_msg(),
            Ev::SceneReady => {
                if let Some((key, w, h, px)) = self.painting.take().and_then(|r| r.try_recv().ok()) {
                    let dc = unsafe { GetDC(Some(self.hwnd)) };
                    self.wall = Some((key, Surface::from_pixels(dc, &px, w, h)));
                    unsafe { ReleaseDC(Some(self.hwnd), dc) };
                }
            }
            Ev::MouseDown(x, y, b) => self.mouse_down(x, y, b),
            Ev::MouseUp(x, y) => self.mouse_up(x, y),
            Ev::MouseMove(x, y, left) => {
                paint = self.mouse_move(x, y, left);
                // Plain hover only updates hit testing and animation, never the child layout.
                if !left && !paint {
                    return;
                }
            }
            Ev::MouseLeave => {
                self.side_hover(false);
                paint = self.hover.take().is_some();
            }
            Ev::Pip(id, on, off) => {
                if let Some(i) = self.index(id) {
                    self.tabs[i].pip = on;
                }
                if !on && !off {
                    self.modals.push(Modal::Msg(tr("Tidak ada video yang bisa dipindah di halaman ini. Putar videonya dulu, lalu coba lagi.").into()));
                }
            }
            Ev::Import(f) => self.import(&f),
            Ev::ImportFile => self.modals.push(Modal::ImportFile),
            Ev::PassFile(f) => match std::fs::read(&f).ok().and_then(|b| crate::passwords::read(&b)) {
                Some((v, skipped)) if !v.is_empty() => self.modals.push(Modal::AskPass(v, skipped)),
                _ => self.modals.push(Modal::Msg(tr("Tidak ada kata sandi situs di berkas itu. Pakai berkas CSV hasil ekspor kata sandi dari browser atau pengelola kata sandi.").into())),
            },
            Ev::PassGo(v) => {
                if self.dl_running() {
                    self.modals.push(Modal::Msg(tr("Tunggu unduhan selesai dulu, lalu coba lagi.").into()));
                } else {
                    self.pass_in = Some(v);
                    self.restart_engine();
                }
            }
            Ev::ExportMarks(f) => {
                let m = match std::fs::write(&f, crate::shell::to_html(&self.marks)) {
                    Ok(_) => trf("{} bookmark disimpan ke berkas.", &[&self.marks.len()]),
                    Err(e) => format!("{}\n\n{e}", tr("Bookmark gagal disimpan ke berkas.")),
                };
                self.modals.push(Modal::Msg(m));
            }
            Ev::BackupProfile(f) => {
                let sites = crate::shield::current();
                let m = match store::export_profile_backup(&f, &self.set, &self.marks, &sites, &self.zooms) {
                    Ok(n) => trf("Profil dicadangkan ({} bookmark, terverifikasi SHA-256).", &[&n]),
                    Err(e) => format!("{}\n\n{e}", tr("Gagal mencadangkan profil.")),
                };
                self.modals.push(Modal::Msg(m));
            }
            Ev::RestoreProfile(f) => {
                if self.private {
                    return;
                }
                let m = match store::import_profile_backup(&f, &self.dir) {
                    Ok(restored) => {
                        self.set = restored.settings;
                        self.marks = restored.bookmarks;
                        self.zooms = restored.zooms;
                        crate::shield::load(&self.dir);
                        lang::set(self.set.lang.min(lang::LANGS.len() - 1));
                        self.apply_mode();
                        self.switch_blocker();
                        self.rescale();
                        self.turn_around();
                        trf("Profil dipulihkan ({} bookmark, SHA-256 cocok).", &[&self.marks.len()])
                    }
                    Err(e) => format!("{}\n\n{e}", tr("Gagal memulihkan profil.")),
                };
                self.modals.push(Modal::Msg(m));
            }
            Ev::Ext(e) => self.ext_event(e),
            Ev::ExtMsg => self.ext_msg(),
            Ev::InstallCrx(id) => self.fetch_ext(id),
            Ev::TrReq(id, raw) => {
                let v = serde_json::from_str::<serde_json::Value>(&raw).unwrap_or_default();
                if v["kind"] == "state" {
                    if let Some(i) = self.index(id) {
                        self.tabs[i].translated = v["on"] == true;
                        self.tabs[i].translating = v["busy"] == true;
                    }
                } else {
                    let (tx, hwnd) = (self.tr_tx.clone(), self.hwnd.0 as isize);
                    std::thread::spawn(move || {
                        if let Some(reply) = crate::translate::handle_req(&raw) {
                            let _ = tx.send((id, reply));
                            let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_TRANSLATE, WPARAM(0), LPARAM(0)) };
                        }
                    });
                    paint = false;
                }
            }
            Ev::TrMsg => {
                while let Ok((id, reply)) = self.tr_rx.try_recv() {
                    if let Some(v) = self.index(id).and_then(|i| self.tabs[i].view.as_ref()) {
                        v.post_msg(&reply);
                    }
                }
                paint = false;
            }
            Ev::TrPage => {
                let t = &self.tabs[self.active];
                match &t.view {
                    Some(v) if t.page == Page::Web && t.url.starts_with("http") => v.translate_page(&self.set.tr_lang),
                    _ => self.modals.push(Modal::Msg(tr("Buka halaman web dulu untuk memakai fitur ini.").into())),
                }
            }
            Ev::TrRestore => {
                if let Some(v) = self.cur().view.as_ref() {
                    v.translate_restore();
                }
            }
            Ev::TrQuick => {
                self.set.tr_quick = !self.set.tr_quick;
                self.save_settings();
                self.sync_translate_cfg();
            }
            Ev::TrLang(code) => {
                self.set.tr_lang = code;
                self.save_settings();
                self.sync_translate_cfg();
                self.handle(Ev::TrPage);
            }
            Ev::LoadCrx if !self.private => self.modals.push(Modal::LoadCrx),
            Ev::LoadCrx => {}
            Ev::LoadFolder if !self.private => self.modals.push(Modal::LoadFolder),
            Ev::LoadFolder => {}
            Ev::FolderPicked(path) => self.open_ext_folder(path),
            Ev::DownloadDir(path) => {
                // The usual folder is kept as "none chosen", so that it follows Windows when Downloads moves.
                self.set.downloads = if path == crate::media::default_dir() { String::new() } else { path.display().to_string() };
                self.save_settings();
                if let Some(v) = self.tabs.iter().find_map(|t| t.view.as_ref()) {
                    v.download_dir(&self.set.downloads); // applies to every tab
                }
            }
            Ev::CrxPicked(path) => self.open_crx(path),
            Ev::Wheel(d) if self.over_side() => self.side_scroll -= d * self.s(74) / 120,
            Ev::Wheel(d) => self.scroll = (self.scroll - d * self.s(90) / 120).clamp(0, self.scroll_max),
            Ev::Scroll(k) if self.cur().page != Page::Web => {
                let page = (self.content.bottom - self.content.top - self.s(70)).max(self.s(60));
                let to = match VIRTUAL_KEY(k) {
                    VK_HOME => 0,
                    VK_END => self.scroll_max,
                    VK_PRIOR => self.scroll - page,
                    VK_NEXT => self.scroll + page,
                    VK_UP => self.scroll - self.s(60),
                    _ => self.scroll + self.s(60),
                };
                self.scroll = to.clamp(0, self.scroll_max);
            }
            Ev::Scroll(_) => paint = false,
            Ev::Seek => {
                let t = win_text(self.seek_box);
                if t != self.seek {
                    self.seek = t;
                    self.scroll = 0;
                }
            }
            Ev::SeekFocus if self.seek_shown() => {
                self.focus_seek();
                unsafe { SendMessageW(self.seek_box, 0x00B1 /* EM_SETSEL */, Some(WPARAM(0)), Some(LPARAM(-1))) };
            }
            Ev::SeekFocus => paint = false,
            Ev::SeekOpen => {
                if !self.seek.trim().is_empty() && self.row_count() > 0 {
                    self.row_click(0);
                }
            }
            Ev::SeekClear => {
                // The first press empties the box, the second one leaves it.
                if self.seek.is_empty() {
                    let _ = unsafe { SetFocus(Some(self.hwnd)) };
                }
                self.clear_seek();
                self.scroll = 0;
            }
            Ev::UrlTyped => {
                self.typed = true;
                let t = self.edit_text();
                self.sugg = suggest(&t, &self.marks, &self.history, if self.mini_mode { 5 } else { 7 });
                // Only after one more letter at the end: never while erasing, and not for pasted text.
                let more = t.strip_prefix(self.last_typed.as_str()).is_some_and(|x| x.chars().count() == 1);
                self.fill = if more && !self.set.no_complete { store::complete(&t, &self.marks, &self.history) } else { None };
                self.last_typed = t.clone();
                self.cur().set_draft_url(&t);
                if let Some((full, _)) = self.fill.clone() {
                    self.set_edit(&full);
                    // The added part is selected, so the next letter replaces it.
                    let _ = unsafe { SendMessageW(self.edit, 0x00B1, Some(WPARAM(self.last_typed.len())), Some(LPARAM(full.len() as isize))) };
                }
                self.sugg_sel = -1;
                self.show_suggest();
                paint = false;
            }
            Ev::UrlEnter => {
                let t = self.edit_text();
                if !t.trim().is_empty() {
                    if !self.typed_dns(&t) {
                        let u = self.filled().unwrap_or_else(|| store::resolve(&t, self.set.search_base()));
                        self.navigate(&u);
                    }
                }
            }
            Ev::EditMenu => {
                if unsafe { GetFocus() } != self.edit {
                    self.focus_url();
                }
                self.modals.push(Modal::EditMenu);
            }
            Ev::MediaFound(id, item) => {
                if let Some(i) = self.index(id) {
                    crate::media::merge_item(&mut self.tabs[i].media, item);
                }
            }
            Ev::MediaPage(id, v) => {
                let Some(i) = self.index(id) else { return };
                let t = &mut self.tabs[i];
                t.media_wait = t.media_wait.saturating_sub(1);
                let (title, ua, items) = crate::media::parse_page(&v);
                let url = t.url.clone();
                crate::media::enrich_from_dom(&mut t.media, if title.is_empty() { &t.title } else { &title }, &ua, &items, &url);
                for m in t.media.iter_mut().filter(|m| m.kind == crate::media::Kind::Hls && !m.probed).take(4) {
                    let Some(v) = &t.view else { break };
                    m.probed = true;
                    t.media_wait += 1;
                    let item = m.clone();
                    v.cookies_for(&m.url, move |cookie| post(Ev::MediaProbe(id, item, cookie)));
                }
                self.media_ready(id);
            }
            Ev::MediaProbe(id, item, cookie) => {
                self.media_probe(id, item.canonical.clone(), move || crate::media::probe_hls(&item, &cookie));
            }
            Ev::MediaMsg => {
                while let Ok((id, of, items)) = self.media_rx.try_recv() {
                    let Some(i) = self.index(id) else { continue };
                    let t = &mut self.tabs[i];
                    // The tab moved to another page while this was being read.
                    if t.media_wait == 0 {
                        continue;
                    }
                    t.media_wait -= 1;
                    let Some(at) = t.media.iter().position(|m| m.canonical == of) else { continue };
                    // The playlist makes room for the qualities it lists.
                    t.media.remove(at);
                    items.into_iter().for_each(|m| crate::media::merge_item(&mut t.media, m));
                    self.media_ready(id);
                }
            }
            Ev::MediaDl(item) => {
                let t = &self.tabs[self.active];
                let keep = !self.private && t.burn.is_none();
                match &t.view {
                    Some(v) => {
                        let url = item.url.clone();
                        v.cookies_for(&url, move |cookie| post(Ev::MediaGo(item, cookie, keep)));
                    }
                    None => post(Ev::MediaGo(item, String::new(), keep)),
                }
            }
            Ev::MediaGo(item, cookie, keep) if self.set.ask_dl => self.modals.push(Modal::SaveAs(Save::Media(item, cookie, keep))),
            Ev::MediaGo(item, cookie, keep) => self.dl_media(item, cookie, keep, None),
            Ev::MediaTo(item, cookie, keep, dir) => self.dl_media(item, cookie, keep, Some(dir)),
            Ev::Tool(i) => {
                self.set.tools = if i == ui::TOOL_RESET { store::TOOLS_DEFAULT } else { self.set.tools ^ 1 << i };
                self.save_settings();
            }
            Ev::HomePart(i) => {
                self.set.home = if i == ui::TOOL_RESET { store::HOME_DEFAULT } else { self.set.home ^ 1 << i };
                self.save_settings();
            }
            Ev::Awake(url) => {
                if store::on_site(&self.set.awake, &url) {
                    self.set.awake.retain(|d| !store::on_site(std::slice::from_ref(d), &url));
                } else {
                    self.keep_awake(&url);
                }
                self.save_settings();
            }
            Ev::EditDo(m) => unsafe {
                let _ = SetFocus(Some(self.edit));
                // Sent through the queue: the box answers with EN_CHANGE, which needs this App.
                let all = m == 0x00B1; // EM_SETSEL
                let _ = PostMessageW(Some(self.edit), m, WPARAM(0), LPARAM(if all { -1 } else { 0 }));
            },
            Ev::PasteGo => {
                let t = store::one_line(&crate::clip_text(self.hwnd));
                if !t.is_empty() {
                    self.set_edit(&t);
                    self.typed = true;
                    self.handle(Ev::UrlEnter);
                }
            }
            Ev::UrlRetype => {
                self.unfill();
                paint = false;
            }
            Ev::UrlEsc => {
                self.unfill();
                if self.sugg.is_empty() {
                    self.typed = false;
                    self.mini_url_open = false;
                    self.cur().draft_url = None;
                    self.shown_url.1 = "\0".into();
                    self.sync();
                    if self.cur().page != Page::Home {
                        self.focus_content();
                    }
                }
                self.hide_suggest();
            }
            Ev::UrlArrow(d) => {
                if !self.sugg.is_empty() {
                    let n = self.sugg.len() as i32;
                    self.sugg_sel = if self.sugg_sel < 0 && d < 0 { n - 1 } else { (self.sugg_sel + d).rem_euclid(n) };
                    let u = self.sugg[self.sugg_sel as usize].url.clone();
                    self.set_edit(&u);
                    unsafe {
                        SendMessageW(self.edit, 0x00B1, Some(WPARAM(u.len())), Some(LPARAM(u.len() as isize)));
                        let _ = InvalidateRect(Some(self.popup), None, false);
                    }
                }
                paint = false;
            }
            Ev::UrlBlur => {
                self.hide_suggest();
                if self.mini_mode && self.mini_url_open {
                    self.mini_url_open = false;
                }
            }
            Ev::BossToggle => self.toggle_boss_hide(),
            Ev::SuggestClick(y) => {
                let i = (y / self.s(40)).max(0) as usize;
                if let Some(b) = self.sugg.get(i) {
                    let u = b.url.clone();
                    self.navigate(&u);
                }
            }
            Ev::DlAsk(a) => self.modals.push(Modal::SaveAs(Save::File(a))),
            Ev::Zoomed(id) => {
                if let Some(i) = self.index(id) {
                    if self.tabs[i].zoom_due {
                        self.fit_zoom(i);
                    } else {
                        self.keep_zoom(i);
                    }
                }
                paint = false;
            }
            Ev::DlNew(id, op) => {
                self.dl_new(id, op);
                // A download link is not a page: the address returns to the page being shown.
                if let Some(i) = self.index(id) {
                    let src = self.tabs[i].view.as_ref().map(|v| v.source()).unwrap_or_default();
                    if src.starts_with("http") || src.starts_with("file") {
                        self.tabs[i].url = src;
                    } else {
                        self.tabs[i].page = Page::Downloads;
                    }
                }
            }
            Ev::SideTick => {
                let _ = unsafe { KillTimer(Some(self.hwnd), 5) };
                if !self.side_hot && self.side_open && (POP_OPEN.get() || self.pressed.is_some()) {
                    // A menu of the panel is open, or a tab is being dragged: wait.
                    unsafe { SetTimer(Some(self.hwnd), 5, 260, None) };
                    return;
                }
                paint = self.side_open != self.side_hot;
                self.side_open = self.side_hot;
            }
            Ev::WebBack(x, y) => {
                // While the tab has history, the web engine goes back. Once it runs out, do the same as the Back
                // button.
                let a = self.content;
                let t = &self.tabs[self.active];
                let inside = x >= a.left && x < a.right && y >= a.top && y < a.bottom;
                if inside && t.page == Page::Web && !t.back && !t.creating {
                    self.command(Cmd::Back);
                }
            }
            Ev::DlTick => {
                self.dl_poll();
                paint = !self.minimized;
            }
            Ev::LoginDone => self.login_done(),
            Ev::SyncDone => self.sync_done(),
            Ev::Dom(id) => {
                if let Some(i) = self.index(id) {
                    let t = &mut self.tabs[i];
                    t.translated = false;
                    t.translating = false;
                    if let Some(v) = &t.view { v.paper(0xffffff); }
                }
                paint = false;
            }
            Ev::Peek => {
                let mut p = POINT::default();
                let mut r = RECT::default();
                unsafe {
                    let _ = GetCursorPos(&mut p);
                    let _ = ScreenToClient(self.hwnd, &mut p);
                    let _ = GetClientRect(self.hwnd, &mut r);
                }
                let typing = unsafe { GetFocus() } == self.edit;
                let dragging = self.peek && (unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000) != 0;
                let inside = p.x >= 0 && p.x < r.right;
                let trigger = if self.mini_mode { self.s(14) } else { 1 };
                let stay = if self.mini_mode { self.s(28) + self.s(12) } else { self.chrome_h() + self.s(24) };
                let want = (self.mini_mode && self.mini_url_open)
                    || (inside && p.y >= 0 && (p.y <= trigger || self.peek && p.y < stay))
                    || self.peek && (typing || self.pop.is_some() || !self.sugg.is_empty() || dragging);
                let changed = want != self.peek;
                self.peek = want;
                if self.mini_mode {
                    if changed {
                        self.sync_mini_bar();
                    }
                    paint = false;
                    layout = false;
                } else {
                    paint = changed;
                    layout = changed;
                }
            }
            Ev::Key(k) => match VIRTUAL_KEY(k) {
                VK_RIGHT if lang::rtl() => self.intro_go(1),
                VK_RETURN | VK_RIGHT => self.intro_go(0),
                VK_LEFT => self.intro_go(!lang::rtl() as _),
                _ => paint = false,
            },
            Ev::Anim => self.step(),
            Ev::Theme => {
                paint = self.set.mode == 0 && crate::system_dark() != self.dark;
                if paint {
                    self.apply_mode();
                }
            }
            Ev::Douse => {
                let mut n = 0;
                for t in self.tabs.iter_mut().filter(|t| t.can_sleep(&self.set.awake)) {
                    let tid = t.id;
                    if let Some(v) = &mut t.view {
                        v.suspend(tid);
                        n += 1;
                    }
                }
                self.doused = Some((self.mem_total(), if n == 0 { Some(0) } else { None }, Instant::now()));
            }
            Ev::Section(i) => {
                self.section = i;
                self.clear_seek();
                self.scroll = 0;
                self.open_page(Page::Settings);
            }
            Ev::Refuel(id) => {
                let end = self.fuse();
                if let Some(i) = self.index(id) {
                    self.tabs[i].burn = Some(end);
                }
            }
            Ev::PickImage => self.modals.push(Modal::PickImage),
            Ev::ForceQuit => {
                self.dl_guard(None);
                self.save_all();
                self.modals.push(Modal::Destroy);
            }
            Ev::PopMove(x, y) => {
                self.pop_move(x, y);
                paint = false;
            }
            Ev::PopClick(x, y) => self.pop_click(x, y),
            Ev::PopKey(k) => {
                self.pop_key(k);
                paint = false;
            }
            Ev::PopBlur => {
                // Ignore stale news when another menu is already open. A question does not disappear just because
                // the user switched to another application.
                let fg = unsafe { GetForegroundWindow() };
                let mut pid = 0;
                unsafe { GetWindowThreadProcessId(fg, Some(&mut pid)) };
                let away = pid != std::process::id();
                if fg != self.menu && !(away && self.asking()) {
                    self.close_pop();
                }
                paint = false;
            }
        }
        if layout {
            self.sync();
        }
        self.drive();
        if paint && !self.chrome_hidden() {
            let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
        }
        if paint && self.mini_mode && (self.peek || self.mini_url_open) && !self.boss_hidden && !self.minimized {
            let _ = unsafe { InvalidateRect(Some(self.mini_bar), None, false) };
        }
    }

    /// Turn the animation timer on or off as needed.
    fn drive(&mut self) {
        self.side_timers();
        let ms = if self.chrome_hidden() {
            0
        } else if self.easing() {
            15
        } else if self.intro.is_some() || self.tabs.iter().any(|t| t.loading) {
            33
        } else {
            0
        };
        if ms != self.anim_ms {
            self.anim_ms = ms;
            unsafe {
                if ms == 0 {
                    let _ = KillTimer(Some(self.hwnd), 2);
                } else {
                    SetTimer(Some(self.hwnd), 2, ms, None);
                }
            }
        }
    }

    /// Timers that only run when needed: downloads (3) and hover-peek in full screen / Work Mini Mode (4).
    fn side_timers(&mut self) {
        let want = (self.dl_running(), self.user_full || (self.mini_mode && !self.boss_hidden && !self.minimized));
        for (id, ms, on, was) in [(3, 250, want.0, self.timers.0), (4, 120, want.1, self.timers.1)] {
            unsafe {
                if on && !was {
                    SetTimer(Some(self.hwnd), id, ms, None);
                } else if was && !on {
                    let _ = KillTimer(Some(self.hwnd), id);
                }
            }
        }
        self.timers = want;
    }

    fn fuse(&self) -> Instant {
        Instant::now() + Duration::from_secs(self.set.burn_min * 60)
    }

    fn view_ready(&mut self, id: u64, r: windows::core::Result<ICoreWebView2Controller>) {
        crate::prof("view_ready_enter");
        let i = self.index(id);
        let ctl = match r {
            Ok(c) if id == engine::POP_ID => return self.ext_view(c),
            Ok(c) => c,
            Err(e) => {
                if let Some(i) = i {
                    self.view_failed(i, &e);
                }
                return;
            }
        };
        let (Some(i), Some(env)) = (i, &self.env) else {
            let _ = unsafe { ctl.Close() }; // the tab was closed while the engine was still being prepared
            return;
        };
        let normal = self.tabs[i].burn.is_none();
        let fresh = self.blocker.take().and_then(|b| b.join().ok()).flatten() == Some(true);
        crate::prof(if fresh { "blocker_joined_fresh" } else { "blocker_joined_warm" });
        let shield_dir = crate::blocker::home().filter(|_| fresh && normal && !self.private && self.set.adblock);
        match View::new_with_shield(ctl, env, id, shield_dir.map(|d| d.as_path())) {
            Ok(mut v) => {
                crate::prof("view_new_done");
                let web = self.web_rect(self.client_w());
                crate::inspeksi::watch(v.process());
                v.download_dir(&self.set.downloads);
                v.bounds(web);
                // Avoid hiding a new foreground controller only to show it again in sync().
                let t = &mut self.tabs[i];
                let visible = i == self.active && t.page == Page::Web && !self.minimized && self.intro.is_none() && t.err.is_none();
                v.show(visible);
                v.mute(t.muted);
                let url = t.url.clone();
                t.creating = false;
                t.shown = visible;
                if visible { t.seen = Instant::now(); }
                t.view = Some(v);
                // Extensions are prepared before the first page loads.
                if normal && (!std::mem::replace(&mut self.ext_synced, true) || self.has_stale()) {
                    self.sync_exts();
                }
                self.arm_scripts();
                let t = &mut self.tabs[i];
                if let Some(v) = &t.view {
                    // When shield_dir was Some, View::new_with_shield already armed the full in-memory
                    // EasyList/EasyPrivacy (`hosts.txt`) filter and started native DNR compilation in parallel,
                    // so the first page navigates immediately with full ad protection from request #1.
                    if shield_dir.is_none() {
                        v.use_blocker(fresh);
                    }
                    v.first(id, &url);
                }
                if visible && unsafe { GetFocus() } != self.edit {
                    if let Some(v) = &t.view { v.focus(); }
                }
            }
            Err(e) => self.view_failed(i, &e),
        }
    }

    fn command(&mut self, c: Cmd) {
        if c == Cmd::Reload && self.cur().err.is_some() {
            let u = self.cur().url.clone();
            self.navigate(&u);
            return;
        }
        if self.intro.is_some() && !matches!(c, Cmd::Quit | Cmd::Fullscreen | Cmd::Unfull) {
            return;
        }
        let n = self.tabs.len();
        match c {
            Cmd::NewTab => {
                let own = self.ext_newtab();
                let i = self.add_tab(own.as_deref().unwrap_or("madify://home"), "");
                self.activate(i);
                if own.is_some() {
                    self.focus_url();
                }
            }
            Cmd::Burn => {
                let i = self.add_tab("madify://home", "");
                self.tabs[i].burn = Some(self.fuse());
                self.activate(i);
            }
            Cmd::CloseTab => self.close(self.active, false),
            Cmd::Reopen => {
                if let Some((u, _)) = self.closed.pop() {
                    self.open_new(&u);
                }
            }
            Cmd::NextTab => self.activate((self.active + 1) % n),
            Cmd::PrevTab => self.activate((self.active + n - 1) % n),
            Cmd::TabN(8) => self.activate(n - 1),
            Cmd::TabN(i) => {
                if i < n {
                    self.activate(i);
                }
            }
            Cmd::FocusUrl => {
                if self.user_full {
                    self.user_full = false;
                    self.sync();
                }
                if self.mini_mode && !self.mini_url_open {
                    self.mini_url_open = true;
                    self.peek = true;
                    self.sync_mini_bar();
                }
                self.focus_url();
            }
            Cmd::Reload => {
                let t = self.cur();
                match (t.page, &t.view) {
                    (Page::Web, Some(v)) if t.loading => v.stop(),
                    (Page::Web, Some(v)) => v.reload(),
                    _ => self.entered_page(),
                }
            }
            Cmd::Back => {
                let t = self.cur();
                if t.page == Page::Web {
                    match &t.view {
                        Some(v) if t.back => v.back(),
                        _ => {
                            t.page = Page::Home;
                            self.focus_content();
                        }
                    }
                } else if t.page != Page::Home {
                    t.page = Page::Home;
                    self.focus_content();
                }
            }
            Cmd::Forward => {
                let t = self.cur();
                if t.page != Page::Web && !t.url.is_empty() {
                    t.page = Page::Web;
                    self.entered_page();
                    self.focus_content();
                } else if let Some(v) = &t.view {
                    v.forward();
                }
            }
            Cmd::Translate => {
                let on = self.tabs[self.active].translated;
                self.handle(if on { Ev::TrRestore } else { Ev::TrPage });
            }
            Cmd::Media => {
                let t = &mut self.tabs[self.active];
                match &t.view {
                    Some(_) if t.media_wait > 0 => {}
                    Some(_) if t.page == Page::Web && crate::media::refused(&t.url) => {
                        self.modals.push(Modal::Msg(tr("YouTube tidak mengizinkan unduhan, jadi HYUN tidak menyediakannya di sini.").into()));
                    }
                    Some(v) if t.page == Page::Web && t.url.starts_with("http") => {
                        t.media_wait = 1;
                        v.ask_media(t.id);
                    }
                    _ => self.modals.push(Modal::Msg(tr("Buka halaman web dulu untuk memakai fitur ini.").into())),
                }
            }
            Cmd::Home => {
                self.cur().page = Page::Home;
                self.cur().draft_url = None;
                self.typed = false;
                self.focus_content();
            }
            Cmd::Star => {
                let t = &self.tabs[self.active];
                if t.page == Page::Web && !self.private {
                    let b = Bookmark { url: t.url.clone(), title: t.label().into(), ..Default::default() };
                    match self.marks.iter().position(|m| m.url == b.url) {
                        Some(i) => {
                            self.marks.remove(i);
                        }
                        None => {
                            if let Some(bytes) = self.fav_bytes.get(host_of(&b.url)) {
                                let _ = std::fs::write(store::icon_file(&self.dir, host_of(&b.url)), bytes);
                            }
                            self.marks.push(b);
                        }
                    }
                    self.save_marks();
                    self.load_icons();
                }
            }
            Cmd::History => self.open_page(Page::History),
            Cmd::Bookmarks => self.open_page(Page::Bookmarks),
            Cmd::Settings => self.open_page(Page::Settings),
            Cmd::Memory => self.open_page(Page::Memory),
            Cmd::Downloads => self.open_page(Page::Downloads),
            Cmd::Extensions => self.open_page(Page::Extensions),
            Cmd::SideTabs => {
                self.side_turn();
                self.save_settings();
            }
            Cmd::Pip | Cmd::Reader | Cmd::Print | Cmd::SavePage | Cmd::ZoomIn | Cmd::ZoomOut | Cmd::ZoomReset => {
                let dark = self.dark;
                let mini_auto = self.mini_mode.then(|| mini_zoom_for((self.client_w() * 96 / self.screen_dpi.max(96)).max(1)));
                let t = self.cur();
                match (t.page, &t.view) {
                    (Page::Web, Some(v)) => match c {
                        Cmd::Pip => v.pip(t.id),
                        Cmd::Reader => v.reader(dark),
                        Cmd::Print => v.print(),
                        Cmd::SavePage => v.save_page(),
                        Cmd::ZoomIn => v.zoom(0.1),
                        Cmd::ZoomOut => v.zoom(-0.1),
                        _ => match mini_auto {
                            Some(z) => v.zoom_to(z),
                            None => v.zoom(0.0),
                        },
                    },
                    _ => self.modals.push(Modal::Msg(tr("Buka halaman web dulu untuk memakai fitur ini.").into())),
                }
                if c == Cmd::ZoomReset {
                    self.mini_zoom_override = None;
                }
                if matches!(c, Cmd::ZoomIn | Cmd::ZoomOut | Cmd::ZoomReset) {
                    self.keep_zoom(self.active);
                }
            }
            Cmd::Private => self.modals.push(Modal::Private),
            Cmd::ToggleBar => {
                self.set.bookmark_bar = !self.set.bookmark_bar;
                self.save_settings();
            }
            Cmd::Fullscreen => {
                if self.page_full {
                    return;
                }
                if self.mini_mode {
                    self.toggle_mini_mode();
                }
                self.set_full(!self.user_full);
            }
            Cmd::MiniMode => self.toggle_mini_mode(),
            Cmd::BossKey => self.toggle_boss_hide(),
            Cmd::Unfull => self.set_full(false),
            Cmd::Quit => self.quit(),
        }
    }

    /// Register (or update) the system-wide Boss Key with Windows (`RegisterHotKey`).
    /// Only one instance owns a global hotkey; private windows skip registration to avoid stealing it.
    pub(super) fn register_boss_hotkey(&mut self, warn: bool) {
        if self.private {
            return;
        }
        let chord = keys::chord_for(Cmd::BossKey).unwrap_or(0);
        if !crate::sync_boss_hotkey(self.hwnd, chord) && warn {
            self.modals.push(Modal::Msg(tr("Pintasan sembunyikan cepat sedang dipakai aplikasi lain. Pilih kombinasi tombol lain di Pengaturan → Pintasan.").into()));
        }
    }

    /// Enter or leave Work Mini Mode (always-on-top compact floating window with 28px chrome
    /// and event-driven YouTube/TikTok viewport optimization).
    fn toggle_mini_mode(&mut self) {
        if self.intro.is_some() || self.boss_hidden {
            return;
        }
        if !self.mini_mode {
            if self.user_full || self.page_full {
                self.user_full = false;
                self.page_full = false;
                self.apply_fullscreen();
            }
            let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if unsafe { GetWindowPlacement(self.hwnd, &mut wp) }.is_ok() {
                self.mini_saved = Some(wp);
            }
            self.mini_mode = true;
            self.mini_url_open = false;
            self.mini_zoom_override = None;
            self.peek = false;
            MINI_FLAG.set(true);
            engine::MINI_MODE.set(true);
            let target = self.mini_target_rect();
            unsafe {
                if IsZoomed(self.hwnd).as_bool() {
                    let _ = ShowWindow(self.hwnd, SW_RESTORE);
                }
                let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE);
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, style & !(WS_MAXIMIZEBOX.0 as isize));
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    target.left,
                    target.top,
                    target.right - target.left,
                    target.bottom - target.top,
                    SWP_SHOWWINDOW | SWP_FRAMECHANGED,
                );
            }
            crate::set_window_alpha(self.hwnd, self.set.mini_alpha);
            for i in 0..self.tabs.len() {
                if let Some(v) = &self.tabs[i].view {
                    if !v.suspended {
                        v.sync_mini_mode(true);
                        self.fit_zoom(i);
                    }
                }
            }
        } else {
            let mut wr = RECT::default();
            if unsafe { GetWindowRect(self.hwnd, &mut wr) }.is_ok() {
                self.set.mini_place = Some(Place(wr.left, wr.top, wr.right, wr.bottom, false));
                self.save_settings();
            }
            self.mini_mode = false;
            self.mini_url_open = false;
            self.mini_zoom_override = None;
            self.peek = false;
            MINI_FLAG.set(false);
            engine::MINI_MODE.set(false);
            crate::set_window_alpha(self.hwnd, 255);
            unsafe {
                let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE);
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, style | (WS_MAXIMIZEBOX.0 as isize));
                let _ = SetWindowPos(self.hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED);
                if let Some(wp) = self.mini_saved.take() {
                    let _ = SetWindowPlacement(self.hwnd, &wp);
                }
            }
            for i in 0..self.tabs.len() {
                if let Some(v) = &self.tabs[i].view {
                    if !v.suspended {
                        v.sync_mini_mode(false);
                        self.fit_zoom(i);
                    }
                }
            }
        }
        self.sync();
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
    }

    fn mini_target_rect(&self) -> RECT {
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = unsafe { GetMonitorInfoW(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), &mut mi) };
        let work = mi.rcWork;
        let max_w = (work.right - work.left) * 3 / 4;
        let max_h = (work.bottom - work.top) * 3 / 4;
        if let Some(Place(l, t, r, b, _)) = self.set.mini_place {
            let rc = RECT { left: l, top: t, right: r, bottom: b };
            let min_w = 220 * self.screen_dpi / 96;
            let min_h = 160 * self.screen_dpi / 96;
            let on_screen = !unsafe { MonitorFromRect(&rc, MONITOR_DEFAULTTONULL) }.is_invalid();
            if on_screen && (r - l) >= min_w && (b - t) >= min_h && (r - l) <= max_w && (b - t) <= max_h {
                return rc;
            }
        }
        let w = (360 * self.screen_dpi / 96).min(work.right - work.left);
        let h = (204 * self.screen_dpi / 96).min(work.bottom - work.top);
        let pad = 20 * self.screen_dpi / 96;
        RECT { left: work.right - w - pad, top: work.bottom - h - pad, right: work.right - pad, bottom: work.bottom - pad }
    }

    fn cycle_mini_alpha(&mut self) {
        self.set.mini_alpha = next_mini_alpha(self.set.mini_alpha);
        if self.mini_mode {
            crate::set_window_alpha(self.hwnd, self.set.mini_alpha);
            if self.peek || self.mini_url_open {
                crate::set_window_alpha(self.mini_bar, self.set.mini_alpha);
            }
        }
        self.save_settings();
    }

    /// Position, show, or hide the floating 28px Work Mini Mode overlay bar directly on top of WebView2
    /// without altering WebView2's bounds (zero layout shift).
    fn sync_mini_bar(&mut self) {
        let want = self.mini_mode && !self.boss_hidden && !self.minimized && (self.peek || self.mini_url_open);
        unsafe {
            if want {
                let mut r = RECT::default();
                let _ = GetClientRect(self.hwnd, &mut r);
                let bw = r.right.max(1);
                let bh = self.s(28).max(1);
                let mut pt = POINT { x: 0, y: 0 };
                let _ = ClientToScreen(self.hwnd, &mut pt);
                let _ = SetWindowPos(self.mini_bar, Some(HWND_TOPMOST), pt.x, pt.y, bw, bh, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                crate::set_window_alpha(self.mini_bar, self.set.mini_alpha);
                let left_x = self.s(82);
                let mid_w = (bw - self.s(80) - left_x).max(0);
                let show_edit = self.mini_url_open && mid_w >= self.s(40);
                if show_edit {
                    if GetParent(self.edit).ok() != Some(self.mini_bar) {
                        let _ = SetParent(self.edit, Some(self.mini_bar));
                    }
                    let eh = self.s(19).min((bh - self.s(6)).max(1));
                    let ew = (mid_w - self.s(12)).max(0);
                    let ex = side_x(left_x + self.s(6), ew, bw);
                    let ey = (bh - eh) / 2;
                    let bounds = (ex, ey, ew, eh);
                    if self.edit_bounds != Some(bounds) && SetWindowPos(self.edit, None, ex, ey, ew, eh, SWP_NOZORDER | SWP_NOACTIVATE).is_ok() {
                        self.edit_bounds = Some(bounds);
                    }
                    if !IsWindowVisible(self.edit).as_bool() {
                        let _ = ShowWindow(self.edit, SW_SHOWNA);
                    }
                } else if IsWindowVisible(self.edit).as_bool() {
                    let _ = ShowWindow(self.edit, SW_HIDE);
                }
                let _ = InvalidateRect(Some(self.mini_bar), None, false);
            } else {
                if GetParent(self.edit).ok() == Some(self.mini_bar) {
                    let _ = SetParent(self.edit, Some(self.hwnd));
                    self.edit_bounds = None;
                }
                if IsWindowVisible(self.mini_bar).as_bool() {
                    let _ = ShowWindow(self.mini_bar, SW_HIDE);
                }
            }
        }
    }

    /// Global Boss Key handler: instantly hides HYUN from screen & taskbar, mutes unmuted tabs,
    /// and pauses active media; second press restores window, topmost/opacity, and prior mute state
    /// while keeping videos safely paused.
    fn toggle_boss_hide(&mut self) {
        if !self.boss_hidden {
            self.boss_hidden = true;
            self.hide_suggest();
            self.close_pop();
            self.boss_muted_tabs.clear();
            for t in &mut self.tabs {
                if !t.muted {
                    self.boss_muted_tabs.push(t.id);
                    t.muted = true;
                    if let Some(v) = &t.view {
                        v.mute(true);
                    }
                }
                if let Some(v) = &t.view {
                    if !v.suspended && (t.shown || t.audio || t.protect().video_playing) {
                        v.boss_pause();
                    }
                }
            }
            unsafe {
                let _ = ShowWindow(self.mini_bar, SW_HIDE);
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.drive();
        } else {
            self.boss_hidden = false;
            let restore = std::mem::take(&mut self.boss_muted_tabs);
            for tid in restore {
                if let Some(i) = self.index(tid) {
                    self.tabs[i].muted = false;
                    if let Some(v) = &self.tabs[i].view {
                        v.mute(false);
                    }
                }
            }
            unsafe {
                let _ = ShowWindow(self.hwnd, if self.minimized { SW_RESTORE } else { SW_SHOW });
                if self.mini_mode {
                    let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
                    crate::set_window_alpha(self.hwnd, self.set.mini_alpha);
                }
                let _ = SetForegroundWindow(self.hwnd);
            }
            self.sync();
            self.drive();
            let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
        }
    }

    /// Enter or leave full screen. Focus leaves the address box, which gets hidden too, so that F11 and Esc are
    /// still read.
    fn set_full(&mut self, on: bool) {
        self.user_full = on;
        self.peek = false;
        self.sync();
        match (&self.tabs[self.active].view, self.tabs[self.active].page) {
            (Some(v), Page::Web) => v.focus(),
            _ => {
                let _ = unsafe { SetFocus(Some(self.hwnd)) };
            }
        }
    }

    /// Put every tab that may sleep to sleep now (used when the window is minimized). Same rules as `can_sleep`:
    /// tabs that are pinned, audible, in PiP, downloading, or loading keep running.
    fn sleep_all_now(&mut self) {
        for t in self.tabs.iter_mut().filter(|t| t.can_sleep(&self.set.awake)) {
            let tid = t.id;
            if let Some(v) = &mut t.view {
                v.suspend(tid);
            }
        }
    }

    /// Memory saver: put tabs to sleep that are neither visible nor audible.
    fn tick(&mut self) -> bool {
        dl::release_old();
        self.save_all();
        self.maybe_sync();
        let mut changed = self.burn_out();
        if !self.minimized {
            let before = self.mem_total();
            self.mem = engine::memory_report(self.env.as_ref());
            if self.tabs[self.active].page == Page::Memory {
                engine::refresh_frame_pids(self.env.as_ref());
            }
            changed |= before != self.mem_total();
        }
        // The lava only changes on a clear shift, so that the wallpaper is not repainted back and forth.
        let level = self.heat() * 4.0;
        if (level - self.lava as f32).abs() > 0.65 {
            self.lava = level.round() as i32;
        }
        let total = self.mem_total();
        if let Some((before, saved, at)) = &mut self.doused {
            if saved.is_none() && at.elapsed() > Duration::from_millis(2500) {
                *saved = Some(before.saturating_sub(total));
                changed = true;
            } else if at.elapsed() > Duration::from_secs(12) {
                self.doused = None;
                changed = true;
            }
        }
        let over = self.set.mem_limit > 0 && total > self.set.mem_limit;
        self.sys_health = crate::sysmem::SystemHealth::sample();
        self.pressure_tier = self.pressure_tier.update(self.sys_health, over);
        let policy = self.policy();
        let sleep = Duration::from_secs(if self.set.web_eco { policy.sleep_secs } else { self.set.sleep_secs });
        let drop_after = policy.auto_discard_secs.map(Duration::from_secs);
        let idle_ms = crate::shell::idle_ms();
        // Activity in a different application need not delay page maintenance.
        let quiet = idle_ms >= 700 || unsafe { GetForegroundWindow() } != self.hwnd;
        let now = Instant::now();
        let mut arm_pulse = false;
        let current = &mut self.tabs[self.active];
        let prev_eco = current.eco_since;
        current.finish_pending_trim(&self.set, now, quiet);
        arm_pulse |= current.eco_since != prev_eco && current.eco_since.is_some();
        arm_pulse |= current.finish_video_startup(&self.set, now, total, idle_ms >= 1500 && !self.minimized, &policy);
        let under_pressure = over || matches!(self.pressure_tier, crate::sysmem::PressureTier::High | crate::sysmem::PressureTier::Critical);
        if under_pressure && idle_ms >= 5000 && !self.minimized {
            let t = &mut self.tabs[self.active];
            let now = Instant::now();
            if t.needs_reclaim(&self.set, now, policy.reclaim_cooldown_secs) {
                t.tidied = Some(now);
                t.eco_since = Some(now);
                arm_pulse = true;
            }
        }
        if arm_pulse {
            self.arm_eco_timer(2100);
        }
        self.run_tidy(quiet);
        let active_id = self.tabs[self.active].id;
        let pressure = over || self.pressure_tier == crate::sysmem::PressureTier::Critical;
        let hot = if self.minimized || pressure {
            Vec::new()
        } else {
            self.tracker.hot_ids(active_id, now, policy.hot_tab_count, policy.hot_freq_bonus, policy.hot_window_secs)
        };
        for (i, t) in self.tabs.iter_mut().enumerate() {
            // sync() timestamps visibility changes. Keep that timestamp while shown:
            // overwriting it here would immediately cancel the new foreground budget.
            if t.shown {
                continue;
            }
            if !t.can_suspend(&self.set.awake) {
                t.seen = Instant::now();
                continue;
            }
            let idle = t.seen.elapsed();
            let temp = crate::sysmem::TabTracker::classify(
                i == self.active,
                false,
                hot.contains(&t.id),
                idle,
                sleep,
            );
            let tid = t.id;
            let Some(v) = &mut t.view else { continue };
            if !v.suspended && !v.suspending && temp == crate::sysmem::TabTemp::Cold {
                v.suspend(tid);
                changed = true;
            }
            // P0: drop_after is strictly None when user set discard_min == 0 ("Never"),
            // and can_discard protects dirty forms, uploads, calls, media, pinned, and awake sites.
            if drop_after.is_some_and(|d| idle >= d) && i != self.active && t.can_discard(&self.set.awake) {
                t.view = None;
                t.back = false;
                t.fwd = false;
                changed = true;
            }
        }
        if self.intro.is_none() && self.tabs[self.active].page != Page::Home || self.minimized {
            self.wall = None; // the wallpaper bitmap is only kept while the start page is in use
        }
        if self.minimized { self.bar_wall = None; }
        if self.intro.is_none() && self.tabs[self.active].page != Page::Settings || self.minimized {
            self.thumbs.clear();
            self.own_thumb = None;
        }
        let m = unsafe { GetLocalTime() }.wMinute;
        if m != std::mem::replace(&mut self.minute, m) && self.tabs[self.active].page == Page::Home {
            changed = true;
        }
        changed
    }

    fn arm_eco_timer(&self, ms: u32) {
        unsafe { SetTimer(Some(self.hwnd), 6, ms, None); }
    }

    fn disarm_eco_timer(&self) {
        let _ = unsafe { KillTimer(Some(self.hwnd), 6) };
    }

    fn run_eco_tick(&mut self) {
        let idle_ms = crate::shell::idle_ms();
        let quiet = idle_ms >= 700 || unsafe { GetForegroundWindow() } != self.hwnd;
        let now = Instant::now();
        let prev = self.tabs[self.active].eco_since;
        self.tabs[self.active].finish_pending_trim(&self.set, now, quiet);
        if self.tabs[self.active].eco_since != prev && self.tabs[self.active].eco_since.is_some() {
            self.arm_eco_timer(2100);
        }
        self.run_tidy(quiet);
    }

    fn run_tidy(&mut self, quiet: bool) {
        let mut arm_pulse = false;
        let policy = self.policy();
        let now = Instant::now();
        let active_id = self.tabs[self.active].id;
        let hot = self.tracker.hot_ids(active_id, now, policy.hot_tab_count, policy.hot_freq_bonus, policy.hot_window_secs);
        for t in self.tabs.iter_mut().filter(|t| t.tidy > 0 && !t.loading) {
            // Waits until the user is idle for a moment, because the cleanup briefly pauses the page's scripts.
            if t.tidy > 1 || !quiet {
                t.tidy = (t.tidy - 1).max(1);
                continue;
            }
            // Do not disturb Hot, protected, or non-bg-tidy background tabs with post-load CDP GC.
            if !t.shown && (hot.contains(&t.id) || (self.set.web_eco && !policy.bg_tidy_enabled) || !t.can_suspend(&self.set.awake) || !self.tracker.can_trim(t.id, now, policy.tab_trim_cooldown_secs)) {
                t.tidy = 0;
                continue;
            }
            t.tidy = 0;
            if let Some(v) = t.view.as_ref().filter(|v| !v.suspended) {
                t.tidied = Some(now);
                let eco = t.shown && t.eco_allowed(&self.set);
                let bg_retrim = !t.shown && self.set.web_eco && policy.bg_tidy_enabled && t.can_suspend(&self.set.awake);
                t.trim_pending = false;
                t.video_floor_mb = None;
                t.video_trims = 0;
                if eco && t.media_active() && (!t.youtube_watch() || !self.set.web_eco || v.listen.enabled()) {
                    // Preserve the low-latency path for audio, PiP and other media.
                    t.eco_since = Some(now);
                    arm_pulse = true;
                } else {
                    // Release post-load JS heap once while pages are still resident (zero double-evict faults).
                    t.eco_since = None;
                    let cb = (eco || bg_retrim).then_some((t.id, now));
                    let queued = v.tidy(cb);
                    t.tidying = (cb.is_some() && queued).then_some(now);
                }
            }
        }
        if arm_pulse {
            self.arm_eco_timer(2100);
        }
    }

    /// Close Ember tabs whose time is up. A tab that is downloading waits for its download to finish.
    fn burn_out(&mut self) -> bool {
        while let Some(i) = self.tabs.iter().position(|t| t.downloads == 0 && t.burn.is_some_and(|b| b <= Instant::now())) {
            if self.tabs.len() == 1 {
                self.add_tab("madify://home", "");
            }
            self.close(i, true);
        }
        self.tabs.iter().any(|t| t.burn.is_some()) && !self.minimized
    }

    pub(super) fn client_w(&self) -> i32 {
        let mut r = RECT::default();
        let _ = unsafe { GetClientRect(self.hwnd, &mut r) };
        r.right
    }

    /// Position of the web page in the window. `content` itself is always measured from the left.
    fn web_rect(&self, client_w: i32) -> RECT {
        let a = self.content;
        let w = a.right - a.left;
        rect(side_x(a.left, w, client_w), a.top, w, a.bottom - a.top)
    }

    /// The language changed: the layout direction may flip too, so all child windows are laid out again.
    pub(super) fn turn_around(&mut self) {
        self.content = RECT::default();
        crate::edit_side(self.edit);
        crate::edit_side(self.seek_box);
    }

    /// The cursor is over the side tab bar.
    fn over_side(&self) -> bool {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
            let _ = ScreenToClient(self.hwnd, &mut p);
        }
        let x = side_x(p.x, 1, self.client_w());
        x >= 0 && x < self.content.left && p.y >= self.content.top
    }

    /// Take bookmarks from a file, or bookmarks and history from another browser's profile folder.
    fn import(&mut self, file: &std::path::Path) {
        let (file, tmp) = (file.to_path_buf(), self.dir.join("impor-sementara"));
        self.ext_job(move || {
            let (marks, visits) = if file.is_dir() {
                crate::shell::profile(&file, &tmp)
            } else {
                (std::fs::read(&file).ok().and_then(|b| crate::shell::read(&b)), vec![])
            };
            Some(crate::crx::Msg::Imported(marks, visits))
        });
    }

    pub(super) fn imported(&mut self, marks: Option<Vec<Bookmark>>, visits: Vec<Visit>) {
        if marks.is_none() && visits.is_empty() {
            self.modals.push(Modal::Msg(tr("Bookmark itu tidak bisa dibaca.").into()));
            return;
        }
        // The history was readable but the bookmarks were not: do not pretend that everything was moved.
        let none = marks.as_ref().is_none_or(|m| m.is_empty());
        let mut have: std::collections::HashSet<String> = self.marks.iter().map(|m| m.url.clone()).collect();
        let before = self.marks.len();
        self.marks.extend(marks.into_iter().flatten().filter(|b| have.insert(b.url.clone())));
        self.save_marks();
        self.load_icons();
        let marks = self.marks.len() - before;
        let mut msg = trf("{} bookmark ditambahkan. Yang sudah ada tidak digandakan.", &[&marks]);
        if !visits.is_empty() && !self.private {
            let n = self.history.len();
            self.history = sync::merge_history(visits, &self.history);
            self.history_dirty = true;
            msg = trf("{} bookmark dan {} riwayat ditambahkan. Yang sudah ada tidak digandakan.", &[&marks, &self.history.len().saturating_sub(n)]);
        }
        if none {
            msg = format!("{msg}\n\n{}", tr("Bookmark tidak ditemukan. Kalau di browser itu ada, ekspor ke berkas HTML dari sana, lalu pilih “Dari berkas HTML…”."));
        }
        self.modals.push(Modal::Msg(msg));
    }

    fn apply_wallpaper(&mut self, wallpaper: String, private_override: bool) {
        self.set.wallpaper = wallpaper;
        self.private_wall_override = private_override;
        self.wall = None;
        self.bar_wall = None;
        self.own_thumb = None;
        self.save_settings(); // skips private windows
    }

    fn use_image(&mut self, src: PathBuf) {
        let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("jpg").to_ascii_lowercase();
        if Image::from_file(&src).is_none() {
            self.modals.push(Modal::Msg(tr("Gambar itu tidak bisa dibaca. Pakai berkas JPG, PNG, atau BMP.").into()));
            return;
        }
        if self.private {
            match store::import_private_picture(&self.dir, &src) {
                Ok(w) => self.apply_wallpaper(w, true),
                Err(e) => self.modals.push(Modal::Msg(format!("{}\n\n{e}", tr("Wallpaper gagal disimpan.")))),
            }
            return;
        }
        // Copied so that the wallpaper survives when the original image is moved.
        let name = format!("wallpaper-{}.{ext}", now());
        match std::fs::copy(&src, self.dir.join(&name)) {
            Ok(_) => {
                let old = self.set.wallpaper.strip_prefix("file:").map(|n| self.dir.join(n));
                self.apply_wallpaper(format!("file:{name}"), false);
                if let Some(old) = old {
                    let _ = std::fs::remove_file(old);
                }
            }
            Err(e) => {
                let _ = std::fs::remove_file(self.dir.join(&name));
                self.modals.push(Modal::Msg(format!("{}\n\n{e}", tr("Wallpaper gagal disimpan."))));
            }
        }
    }

    // ---- layout ----

    /// Match the child windows (address box, web page) with the state.
    fn sync(&mut self) {
        self.apply_fullscreen();
        FULL.set(self.user_full);
        let mut r = RECT::default();
        let _ = unsafe { GetClientRect(self.hwnd, &mut r) };
        let top = self.chrome_h();
        let side = self.side_w(r.right);
        // Widened side tabs push the page aside instead of narrowing it, so its content is not laid out again.
        let wide = self.side_grows() && self.side_open && side > 0;
        let left = if wide { self.s(224) } else { side };
        let content = rect(left, top, r.right - side, (r.bottom - top).max(0));
        let resized = content != self.content && !self.minimized;
        if resized {
            self.content = content;
            if self.mini_mode && self.mini_zoom_override.is_none() {
                self.fit_zoom(self.active);
            }
        }
        let web = self.web_rect(r.right);
        let (active, min, intro) = (self.active, self.minimized, self.intro.is_some());
        let pressure = (self.set.mem_limit > 0 && self.mem_total() > self.set.mem_limit)
            || self.pressure_tier == crate::sysmem::PressureTier::Critical;
        let now = Instant::now();
        let policy = self.policy();
        let active_id = self.tabs[active].id;
        let hot = if min || pressure {
            Vec::new()
        } else {
            self.tracker.hot_ids(active_id, now, policy.hot_tab_count, policy.hot_freq_bonus, policy.hot_window_secs)
        };
        // Submit the next frame before spending time on background controllers.
        let current = &mut self.tabs[active];
        let visible = current.page == Page::Web && !min && !intro && current.err.is_none();
        let switched_in = visible && !current.shown;
        if visible {
            let low = policy.fg_low_trim && current.shown && current.eco_active(&self.set, now);
            if let Some(v) = &mut current.view {
                if resized || !current.shown {
                    v.bounds(web);
                }
                if !current.shown {
                    v.show(true);
                    current.shown = true;
                    current.seen = now;
                }
                v.set_low_memory(low);
            }
        }
        for (i, t) in self.tabs.iter_mut().enumerate() {
            if i == active && visible {
                continue;
            }
            if t.shown {
                if let Some(v) = &mut t.view {
                    v.show(false);
                }
                t.shown = false;
                t.trim_pending = false;
                t.video_floor_mb = None;
                t.video_trims = 0;
                t.seen = now;
            }
            // Keep the tab-switch click frame O(1): defer background memory target updates on the
            // exact frame a foreground tab becomes visible (prevents 20-tab switch COM overhead).
            if switched_in {
                continue;
            }
            let suspendable = t.can_suspend(&self.set.awake);
            let tab_id = t.id;
            let tidy_done = t.tidy == 0 && !t.tidy_in_flight(now);
            let warm_ready = now.saturating_duration_since(t.seen) >= Duration::from_secs(policy.warm_grace_secs);
            let Some(v) = &mut t.view else { continue };
            if v.suspended || v.suspending {
                continue;
            }
            if hot.contains(&tab_id) || !suspendable {
                v.set_low_memory(false);
            } else if policy.bg_low_before_suspend && self.set.web_eco && tidy_done && warm_ready && self.tracker.can_trim(tab_id, now, policy.tab_trim_cooldown_secs) {
                // Under High/Critical pressure or Extreme mode, gently trim Warm tabs before TrySuspend.
                v.set_low_memory(true);
                self.tracker.mark_trimmed(tab_id, now);
            }
        }
        let h = self.s(19);
        if self.mini_mode {
            self.sync_mini_bar();
        } else {
            unsafe {
                if GetParent(self.edit).ok() == Some(self.mini_bar) {
                    let _ = SetParent(self.edit, Some(self.hwnd));
                    self.edit_bounds = None;
                }
                if IsWindowVisible(self.mini_bar).as_bool() {
                    let _ = ShowWindow(self.mini_bar, SW_HIDE);
                }
            }
            let o = self.omni_rect(r.right);
            let reserve = self.s(34) + self.omni_icons();
            let ew = (o.right - o.left - reserve - self.offer_w).max(0);
            let ex = side_x(o.left + self.s(34), ew, r.right);
            let ey = o.top + (o.bottom - o.top - h) / 2;
            let want = !self.bar_hidden();
            unsafe {
                let bounds = (ex, ey, ew, h);
                if self.edit_bounds != Some(bounds) && SetWindowPos(self.edit, None, ex, ey, ew, h, SWP_NOZORDER | SWP_NOACTIVATE).is_ok() {
                    self.edit_bounds = Some(bounds);
                }
                if IsWindowVisible(self.edit).as_bool() != want && !min {
                    let _ = ShowWindow(self.edit, if want { SW_SHOWNA } else { SW_HIDE });
                }
            }
        }
        // The words typed on one page do not search the other one.
        let page = self.tabs[active].page;
        let seek = self.seek_shown();
        if seek && page != self.seek_page {
            self.seek_page = page;
            self.clear_seek();
        }
        // While it is empty and not in use, the page draws a hint in its place.
        let want = seek && !min && !intro && (!self.seek.is_empty() || unsafe { GetFocus() } == self.seek_box);
        unsafe {
            if seek && !min {
                let b = self.seek_rect();
                let w = (b.right - b.left - self.s(80)).max(0);
                let x = side_x(self.content.left + b.left + self.s(40), w, r.right);
                let _ = SetWindowPos(self.seek_box, None, x, b.top + (b.bottom - b.top - h) / 2, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            if IsWindowVisible(self.seek_box).as_bool() != want && !min {
                if !want && GetFocus() == self.seek_box {
                    let _ = SetFocus(Some(self.hwnd));
                }
                let _ = ShowWindow(self.seek_box, if want { SW_SHOWNA } else { SW_HIDE });
            }
        }
        let t = &self.tabs[active];
        let addr = t.display_address();
        if t.id != self.shown_url.0 || (!self.typed && addr != self.shown_url.1) {
            self.set_edit(addr);
            self.shown_url = (t.id, addr.to_owned());
        }
        let label = t.label();
        if self.shown_title.as_deref() != Some(label) {
            let title = format!("{label} - HYUN{}", if self.private { " (Privat)" } else { "" });
            let wide: Vec<u16> = title.encode_utf16().take(500).collect();
            if unsafe { SetWindowTextW(self.hwnd, &HSTRING::from_wide(&wide)) }.is_ok() {
                self.shown_title = Some(label.to_owned());
            }
        }
    }

    fn apply_fullscreen(&mut self) {
        unsafe {
            if self.full() && self.windowed.is_none() {
                let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE);
                let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                let _ = GetWindowPlacement(self.hwnd, &mut wp);
                self.windowed = Some((style, wp));
                let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                let _ = GetMonitorInfoW(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW.0 as isize));
                let m = mi.rcMonitor;
                let _ = SetWindowPos(self.hwnd, None, m.left, m.top, m.right - m.left, m.bottom - m.top, SWP_NOZORDER | SWP_FRAMECHANGED);
            } else if !self.full() {
                if let Some((style, wp)) = self.windowed.take() {
                    SetWindowLongPtrW(self.hwnd, GWL_STYLE, style);
                    let _ = SetWindowPlacement(self.hwnd, &wp);
                    let _ = SetWindowPos(self.hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
                }
            }
        }
    }

    fn edit_text(&self) -> String {
        unsafe {
            let n = GetWindowTextLengthW(self.edit).max(0) as usize;
            let mut b = vec![0u16; n + 1];
            let n = GetWindowTextW(self.edit, &mut b) as usize;
            String::from_utf16_lossy(&b[..n])
        }
    }

    /// The address to open while the address box shows a completed site name.
    fn filled(&self) -> Option<String> {
        self.fill.as_ref().filter(|f| f.0 == self.edit_text()).map(|f| f.1.clone())
    }

    /// Take the added part out again, leaving what the user typed.
    fn unfill(&mut self) {
        if self.filled().is_some() {
            let t = self.last_typed.clone();
            self.set_edit(&t);
            let _ = unsafe { SendMessageW(self.edit, 0x00B1, Some(WPARAM(t.len())), Some(LPARAM(t.len() as isize))) };
        }
        self.fill = None;
    }

    fn set_edit(&self, s: &str) {
        SETTING_TEXT.set(true);
        let _ = unsafe { SetWindowTextW(self.edit, &HSTRING::from(s)) };
        SETTING_TEXT.set(false);
    }

    // ---- search on Madify's own pages, and the scroll bar ----

    pub(super) fn seek_shown(&self) -> bool {
        match self.tabs[self.active].page {
            Page::Bookmarks => !self.marks.is_empty(),
            p => p == Page::Settings,
        }
    }

    /// Box around the search of the page, counted from the left edge of the page.
    pub(super) fn seek_rect(&self) -> RECT {
        if self.tabs[self.active].page == Page::Settings {
            return self.find_rect();
        }
        let cw = self.content.right - self.content.left;
        let w = self.s(860).min(cw - self.s(40));
        rect((cw - w) / 2, self.content.top + self.s(14), w, self.s(38))
    }

    fn clear_seek(&mut self) {
        self.seek.clear();
        SETTING_TEXT.set(true);
        let _ = unsafe { SetWindowTextW(self.seek_box, w!("")) };
        SETTING_TEXT.set(false);
    }

    fn focus_seek(&self) {
        unsafe {
            let _ = ShowWindow(self.seek_box, SW_SHOWNA); // a hidden window cannot take the focus
            let _ = SetFocus(Some(self.seek_box));
        }
    }

    /// Height of the scroll bar's track and its handle: top and height, relative to the page.
    pub(super) fn bar(&self) -> Option<(i32, i32, i32)> {
        let h = self.content.bottom - self.content.top;
        let track = h - self.s(8);
        if self.scroll_max <= 0 || track < self.s(80) {
            return None;
        }
        let size = ((track as i64 * h as i64 / (h + self.scroll_max) as i64) as i32).max(self.s(36));
        let at = ((track - size) as i64 * self.scroll.clamp(0, self.scroll_max) as i64 / self.scroll_max as i64) as i32;
        Some((track, self.s(4) + at, size))
    }

    fn bar_drag(&mut self, y: i32) {
        if let Some((track, _, size)) = self.bar() {
            let to = self.bar_from.1 as i64 + (y - self.bar_from.0) as i64 * self.scroll_max as i64 / (track - size).max(1) as i64;
            self.scroll = to.clamp(0, self.scroll_max as i64) as i32;
        }
    }

    fn show_suggest(&mut self) {
        if self.sugg.is_empty() {
            self.hide_suggest();
            return;
        }
        let mut r = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut r);
            let (mut x, mut y, w) = if self.mini_mode {
                let pad = self.s(4);
                let w = (r.right - pad * 2).max(self.s(212));
                (pad, self.s(28) + self.s(2), w)
            } else {
                let o = self.omni_rect(r.right);
                let w = o.right - o.left;
                (side_x(o.left, w, r.right), o.bottom + self.s(2), w)
            };
            let mut p = POINT { x, y };
            let _ = ClientToScreen(self.hwnd, &mut p);
            let h = self.s(40) * self.sugg.len() as i32;
            if self.mini_mode {
                let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                if GetMonitorInfoW(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
                    let wk = mi.rcWork;
                    x = p.x.clamp(wk.left, (wk.right - w).max(wk.left));
                    y = if p.y + h > wk.bottom {
                        (p.y - self.s(28) - h - self.s(4)).max(wk.top)
                    } else {
                        p.y
                    };
                    p = POINT { x, y };
                }
            }
            let z = if self.mini_mode { HWND_TOPMOST } else { HWND_NOTOPMOST };
            let _ = SetWindowPos(self.popup, Some(z), p.x, p.y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            let _ = InvalidateRect(Some(self.popup), None, false);
        }
    }

    fn hide_suggest(&mut self) {
        self.sugg.clear();
        self.sugg_sel = -1;
        let _ = unsafe { ShowWindow(self.popup, SW_HIDE) };
    }

    // ---- mouse ----

    fn find(&self, x: i32, y: i32) -> Option<Hit> {
        if self.mini_mode && (self.peek || self.mini_url_open) && y >= 0 && y < self.s(28) {
            if let Some(h) = self.mini_hits.iter().rev().find(|(r, _)| hit(r, x, y)).map(|h| h.1) {
                return Some(h);
            }
        }
        self.hits.iter().rev().find(|(r, _)| hit(r, x, y)).map(|h| h.1)
    }

    /// Drag the pressed tab group, bookmark, or folder to the place under the cursor.
    fn drag(&mut self, p: Hit, x: i32, y: i32) -> bool {
        let Some((r, t)) = self.hits.iter().rev().find(|(r, _)| hit(r, x, y)).copied() else { return false };
        // Only swap when the cursor ends up over the dragged item afterwards, so that it does not flip back and
        // forth.
        let clear = |after: bool, at: i32, lo: i32, hi: i32, len: i32| tab_fits(at, (lo, hi), len, after);
        if let Hit::Group(g) = p {
            let to = match t {
                Hit::Tab(id) | Hit::TabClose(id) | Hit::TabAudio(id) => self.index(id),
                Hit::Group(o) => self.tabs.iter().position(|t| t.group == o),
                _ => None,
            };
            let (Some(to), Some(from)) = (to, self.tabs.iter().position(|t| t.group == g)) else { return false };
            let o = self.tabs[to].group;
            if o == g || self.tabs[to].pinned {
                return false;
            }
            let side = self.set.side_tabs;
            // Extent of one group, or of one tab when `one` is given.
            let span = |g: u8, one: Option<u64>| {
                let mine = |h: Hit| match h {
                    Hit::Tab(id) if one.is_some() => one == Some(id),
                    Hit::Tab(id) => self.index(id).is_some_and(|i| self.tabs[i].group == g),
                    Hit::Group(o) => one.is_none() && o == g,
                    _ => false,
                };
                self.hits.iter().filter(|(_, h)| mine(*h)).fold((i32::MAX, i32::MIN), |(a, b), (r, _)| if side { (a.min(r.top), b.max(r.bottom)) } else { (a.min(r.left), b.max(r.right)) })
            };
            let (a, b) = span(g, None);
            let (lo, hi) = span(o, (o == 0).then_some(self.tabs[to].id));
            let after = to > from;
            if !clear(after, if side { y } else { x }, lo, hi, b - a) {
                return false;
            }
            let near = |t: &Tab| t.group == o && (o != 0 || t.id == self.tabs[to].id);
            let edge = if after { self.tabs.iter().rfind(|t| near(t)) } else { self.tabs.iter().find(|t| near(t)) }.map(|t| t.id);
            let now = self.tabs[self.active].id;
            let (block, mut rest): (Vec<Tab>, Vec<Tab>) = self.tabs.drain(..).partition(|t| t.group == g);
            let at = rest.iter().position(|t| Some(t.id) == edge).map_or(rest.len(), |i| i + after as usize);
            rest.splice(at..at, block);
            self.tabs = rest;
            self.active = self.index(now).unwrap_or(0);
        } else {
            let row = matches!(p, Hit::Row(_));
            let place = |h: Hit| match h {
                Hit::Mark(i) if !row => Some((i, false)),
                Hit::Folder(i) if !row => Some((i, true)),
                Hit::Row(i) | Hit::RowDel(i) if row && self.tabs[self.active].page == Page::Bookmarks => match self.mark_rows().get(i) {
                    Some(Entry::Mark(i)) => Some((*i, false)),
                    Some(Entry::Folder(i, _)) => Some((*i, true)),
                    _ => None,
                },
                _ => None,
            };
            let (Some((from, whole)), Some((to, _))) = (place(p), place(t)) else { return false };
            let a = self.held;
            let ok = if row { clear(to > from, y, r.top, r.bottom, a.bottom - a.top) } else { clear(to > from, x, r.left, r.right, a.right - a.left) };
            if from == to || !ok {
                return false;
            }
            let n = store::shift_mark(&mut self.marks, from, to, whole);
            self.pressed = Some(match p {
                Hit::Mark(_) => Hit::Mark(n),
                Hit::Folder(_) => Hit::Folder(n),
                _ => Hit::Row(self.mark_rows().iter().position(|e| matches!(e, Entry::Mark(i) | Entry::Folder(i, _) if *i == n)).unwrap_or(0)),
            });
        }
        self.dragged = true;
        self.hover = None;
        self.hits.clear(); // the position has changed; filled in again while painting
        true
    }

    /// Drag the pressed tab to the place under the cursor. The places come from what was painted, because pinned tabs are
    /// narrower and group names take room of their own.
    fn drag_tab(&mut self, id: u64, at: i32) -> bool {
        let side = self.set.side_tabs;
        let spots: Vec<(i32, i32, u64)> = self.hits.iter().filter_map(|(r, h)| match *h {
            Hit::Tab(t) => Some(if side { (r.top, r.bottom, t) } else { (r.left, r.right, t) }),
            _ => None,
        }).collect();
        let (Some(lo), Some(hi)) = (spots.iter().map(|s| s.0).min(), spots.iter().map(|s| s.1).max()) else { return false };
        // Past either end counts as the outermost tab.
        let at = at.clamp(lo, hi - 1);
        let (Some(mine), Some(over)) = (spots.iter().find(|s| s.2 == id), spots.iter().find(|s| (s.0..s.1).contains(&at))) else { return false };
        let (Some(from), Some(to)) = (self.index(id), self.index(over.2)) else { return false };
        if from == to || !tab_fits(at, (over.0, over.1), mine.1 - mine.0, to > from) || self.tabs[from].pinned != self.tabs[to].pinned {
            return false;
        }
        let now = self.tabs[self.active].id;
        let t = self.tabs.remove(from);
        self.tabs.insert(to, t);
        self.active = self.index(now).unwrap_or(0);
        self.dragged = true;
        self.hits.clear(); // filled in again while painting
        true
    }

    /// Save the new order once the drag is released.
    fn drop_drag(&mut self) -> bool {
        if !std::mem::take(&mut self.dragged) {
            return false;
        }
        if let Some(Hit::Group(_) | Hit::Tab(_)) = self.pressed.take() {
            self.reorder();
            self.save_all();
        } else {
            self.save_marks();
        }
        true
    }

    fn mouse_down(&mut self, x: i32, y: i32, button: u8) {
        self.drop_drag();
        self.copied = false;
        let h = self.find(x, y);
        match (button, h) {
            (0, Some(Hit::Tab(id))) => {
                if let Some(i) = self.index(id) {
                    if i != self.active {
                        self.activate(i);
                    }
                }
            }
            (0, Some(Hit::Omni)) => self.focus_url(),
            (0, Some(Hit::Seek)) => self.focus_seek(),
            (0, Some(Hit::Bar)) => {
                if let Some((_, top, size)) = self.bar() {
                    let mid = self.content.top + top + size / 2;
                    let inside = (y - mid).abs() <= size / 2;
                    // Outside the handle: bring the handle to the cursor first.
                    self.bar_from = (if inside { y } else { mid }, self.scroll);
                    self.bar_drag(y);
                    self.bar_from = (y, self.scroll);
                }
            }
            (0, _) => {
                if self.cur().page != Page::Web {
                    let _ = unsafe { SetFocus(Some(self.hwnd)) };
                }
            }
            (1, Some(Hit::Tab(id) | Hit::TabClose(id) | Hit::TabAudio(id))) => {
                if let Some(i) = self.index(id) {
                    self.close(i, false);
                }
            }
            (1, Some(Hit::Mark(i))) => {
                let u = self.marks[i].url.clone();
                self.open_new(&u);
            }
            (2, Some(Hit::Tab(id) | Hit::TabClose(id) | Hit::TabAudio(id))) => {
                let m = self.index(id).is_some_and(|i| self.tabs[i].muted);
                self.modals.push(Modal::TabMenu(id, m));
            }
            (2, Some(Hit::Mark(i))) => self.modals.push(Modal::MarkMenu(i)),
            (2, Some(Hit::Folder(i))) => self.modals.push(Modal::FolderMenu(i)),
            (2, Some(Hit::Row(i) | Hit::RowDel(i))) if self.cur().page == Page::Bookmarks => match self.mark_rows().get(i) {
                Some(Entry::Mark(i)) => self.modals.push(Modal::MarkMenu(*i)),
                Some(Entry::Folder(i, _)) => self.modals.push(Modal::FolderMenu(*i)),
                _ => {}
            },
            (2, Some(Hit::Row(i) | Hit::RowDel(i))) => self.modals.push(Modal::RowMenu(i)),
            (2, Some(Hit::Ext(i, ext::OPEN))) => self.modals.push(Modal::ExtOne(i)),
            (2, Some(Hit::Side | Hit::Back | Hit::Forward | Hit::Reload | Hit::Home | Hit::Star | Hit::Translate | Hit::Media | Hit::Menu | Hit::Meter | Hit::Tool(_) | Hit::Ext(0, ext::PUZZLE))) => self.modals.push(Modal::ToolMenu),
            (2, None) if (self.tool_y()..self.base_h()).contains(&y) && !self.bar_hidden() => self.modals.push(Modal::ToolMenu),
            (2, None | Some(Hit::Omni)) if y >= self.content.top && self.cur().page == Page::Home => self.modals.push(Modal::HomeMenu),
            _ => {}
        }
        if button == 0 {
            self.held = self.hits.iter().rev().find(|(r, _)| hit(r, x, y)).map_or(RECT::default(), |h| h.0);
            self.pressed = h;
        }
    }

    fn mouse_up(&mut self, x: i32, y: i32) {
        if self.drop_drag() {
            return;
        }
        let p = self.pressed.take();
        let h = self.find(x, y);
        if self.swap_bar_buttons(p, h) {
            return;
        }
        if p != h {
            return;
        }
        let Some(h) = h else { return };
        match h {
            Hit::Tab(_) | Hit::Omni | Hit::Seek | Hit::Bar => {}
            Hit::SeekClear => self.handle(Ev::SeekClear),
            Hit::TabClose(id) => {
                if let Some(i) = self.index(id) {
                    self.close(i, false);
                }
            }
            Hit::TabAudio(id) => self.handle(Ev::Mute(id)),
            Hit::NewTab => self.command(Cmd::NewTab),
            Hit::Side => {
                self.set.side_shut = !self.set.side_shut;
                self.side_show(false);
                self.save_settings();
            }
            Hit::Back => self.command(Cmd::Back),
            Hit::Forward => self.command(Cmd::Forward),
            Hit::Reload => self.command(Cmd::Reload),
            Hit::Home => self.command(Cmd::Home),
            Hit::Star => self.command(Cmd::Star),
            Hit::Listen => {
                let t = self.cur();
                if let Some(v) = &mut t.view { v.toggle_listen(t.id); }
            }
            Hit::Reader => self.command(Cmd::Reader),
            Hit::Tool(i) => match i as usize {
                ui::LINK => self.copied = !self.cur().address().is_empty() && crate::set_clip(self.hwnd, self.cur().address()),
                ui::HISTORY => self.toggle_page(Page::History),
                ui::MARKS => self.toggle_page(Page::Bookmarks),
                ui::LOADS => self.toggle_page(Page::Downloads),
                ui::OFFICE => self.command(Cmd::MiniMode),
                _ => {}
            },
            Hit::SiteShield => self.modals.push(Modal::ShieldMenu),
            Hit::Translate => self.modals.push(Modal::TranslateMenu),
            Hit::Media => self.command(Cmd::Media),
            Hit::Menu => self.modals.push(Modal::MainMenu),
            Hit::Wall => self.modals.push(Modal::WallMenu),
            Hit::ClearHistory => self.modals.push(Modal::ConfirmClearHistory),
            Hit::AddMark => self.open_add_mark(),
            Hit::Group(g) => self.handle(Ev::Collapse(g)),
            Hit::Close => self.command(Cmd::Quit),
            Hit::MiniUrl => {
                self.mini_url_open = !self.mini_url_open;
                self.peek = self.mini_url_open;
                self.sync_mini_bar();
                if self.mini_url_open {
                    self.focus_url();
                } else {
                    self.focus_content();
                }
            }
            Hit::MiniAlpha => self.cycle_mini_alpha(),
            Hit::MiniExit => self.toggle_mini_mode(),
            Hit::Max if self.user_full => self.set_full(false),
            Hit::Max | Hit::Min => unsafe {
                let how = match h {
                    Hit::Min => SW_MINIMIZE,
                    _ if IsZoomed(self.hwnd).as_bool() => SW_RESTORE,
                    _ => SW_MAXIMIZE,
                };
                let _ = ShowWindow(self.hwnd, how);
            },
            Hit::Meter => self.modals.push(Modal::Meter),
            Hit::DouseBtn => self.handle(Ev::Douse),
            Hit::EcoCycle => {
                let next = match self.set.eco_mode {
                    crate::sysmem::EcoMode::Performance => crate::sysmem::EcoMode::Balanced,
                    crate::sysmem::EcoMode::Balanced => crate::sysmem::EcoMode::Extreme,
                    crate::sysmem::EcoMode::Extreme => crate::sysmem::EcoMode::Performance,
                };
                self.handle(Ev::EcoMode(next));
            }
            Hit::Burn => self.command(Cmd::Burn),
            Hit::Shield => self.handle(Ev::Section(ui::PRIVACY)),
            Hit::Nav(i) => {
                self.section = i;
                self.clear_seek();
                self.scroll = 0;
            }
            Hit::Set(key, v) => self.set_option(key, v),
            Hit::Downloads => self.toggle_page(Page::Downloads),
            Hit::Upgrade => self.upgrade(),
            Hit::NoNews => self.news = None,
            Hit::PickDns => self.handle(Ev::Section(ui::DNS_SEC)),
            Hit::Dl(i, what) => self.dl_act(i, what),
            Hit::Ext(i, what) => self.ext_act(i, what),
            Hit::Intro(how) => self.intro_go(how),
            Hit::Login => self.login(),
            Hit::Logout => {
                self.login = None;
                self.logout();
            }
            Hit::Mark(i) => {
                if let Some(b) = self.marks.get(i) {
                    let u = b.url.clone();
                    self.navigate(&u);
                }
            }
            Hit::Folder(i) => self.modals.push(Modal::FolderList(i)),
            Hit::MoreMarks(n) => self.modals.push(Modal::MoreMarks(n)),
            Hit::Row(i) => self.row_click(i),
            Hit::RowDel(i) => match self.cur().page {
                Page::History => {
                    let n = self.history.len();
                    if i < n {
                        self.history.remove(n - 1 - i);
                        self.history_dirty = true;
                    }
                }
                Page::Bookmarks => match self.mark_rows().get(i) {
                    Some(Entry::Mark(i)) => self.handle(Ev::DelBookmark(*i)),
                    Some(Entry::Folder(i, _)) => self.handle(Ev::FolderAsk(self.marks[*i].folder.clone())),
                    _ => {}
                },
                Page::Memory => {
                    if i < self.tabs.len() {
                        let tid = self.tabs[i].id;
                        if self.tabs[i].view.as_ref().is_some_and(|v| v.suspended) {
                            self.activate(i);
                        } else if self.tabs[i].can_sleep(&self.set.awake) {
                            if let Some(v) = &mut self.tabs[i].view {
                                v.suspend(tid);
                            }
                        }
                    }
                }
                _ => {}
            },
        }
    }

    fn mouse_move(&mut self, x: i32, y: i32, left: bool) -> bool {
        if left && self.pressed == Some(Hit::Bar) {
            let old = self.scroll;
            self.bar_drag(y);
            return self.scroll != old;
        }
        if let (true, Some(Hit::Tab(id))) = (left, self.pressed) {
            if self.drag_tab(id, if self.set.side_tabs { y } else { x }) {
                return true;
            }
        }
        if let (true, Some(p @ (Hit::Group(_) | Hit::Mark(_) | Hit::Folder(_) | Hit::Row(_)))) = (left, self.pressed) {
            // Search results are not in their real order.
            let found = matches!(p, Hit::Row(_)) && !self.seek.trim().is_empty();
            if !found && self.drag(p, x, y) {
                return true;
            }
        } else if !left && self.drop_drag() {
            return true;
        }
        self.side_hover(x >= 0 && x < self.content.left && y >= self.content.top);
        let h = self.find(x, y);
        let changed = h != self.hover;
        self.hover = h;
        changed
    }

    // ---- list pages ----

    /// The open folder, or empty when nothing is left in it.
    pub(super) fn open_dir(&self) -> &str {
        if self.marks.iter().any(|m| m.folder == self.mark_dir) { &self.mark_dir } else { "" }
    }

    pub(super) fn mark_rows(&self) -> Vec<Entry> {
        if self.seek.trim().is_empty() {
            entries(&self.marks, self.open_dir())
        } else {
            store::seek_marks(&self.marks, &self.seek)
        }
    }

    fn row_count(&self) -> usize {
        match self.tabs[self.active].page {
            Page::History => self.history.len(),
            Page::Bookmarks => self.mark_rows().len(),
            Page::Memory => self.tabs.len() + self.mem.len(),
            _ => 0,
        }
    }

    /// Title, description, text on the right, removable. `marks`: the rows of the bookmark page.
    fn row(&self, i: usize, marks: &[Entry]) -> (String, String, String, bool) {
        match self.tabs[self.active].page {
            Page::History => {
                let v = &self.history[self.history.len() - 1 - i];
                (v.title.clone(), v.url.clone(), when(v.time), true)
            }
            Page::Bookmarks => match marks[i] {
                Entry::Up => (tr("Semua bookmark").into(), String::new(), String::new(), false),
                Entry::Folder(i, n) => (self.marks[i].folder.clone(), String::new(), trf("{} bookmark", &[&n]), true),
                Entry::Mark(i) => {
                    // Results come from every folder, so each one tells where it is.
                    let place = if self.seek.trim().is_empty() { String::new() } else { self.marks[i].folder.clone() };
                    (self.marks[i].title.clone(), self.marks[i].url.clone(), place, true)
                }
            },
            _ => {
                if i < self.tabs.len() {
                    let t = &self.tabs[i];
                    let (ws, com, shared) = self.tab_mem_info(i);
                    let host = if t.page == Page::Web { host_of(&t.url) } else { "HYUN" };
                    let share_note = if shared > 1 { format!(" · chung {shared} tab") } else { String::new() };
                    let com_note = if com > 0 { format!(" · Commit {:.0} MB", com as f64 / 1048576.0) } else { String::new() };
                    let sub = format!("{host}{com_note}{share_note}");
                    let right = if ws > 0 { format!("{:.1} MB", ws as f64 / 1048576.0) } else if t.view.is_none() || t.page != Page::Web { "0.0 MB".into() } else { "—".into() };
                    let act = t.can_sleep(&self.set.awake) || t.view.as_ref().is_some_and(|v| v.suspended);
                    (t.label().to_string(), sub, right, act)
                } else {
                    let p = &self.mem[i - self.tabs.len()];
                    let sub = format!("PID {} · Commit {:.1} MB", p.pid, p.commit as f64 / 1048576.0);
                    (tr(&p.name).to_string(), sub, format!("{:.1} MB", p.priv_ws as f64 / 1048576.0), false)
                }
            }
        }
    }

    fn row_click(&mut self, i: usize) {
        match self.cur().page {
            Page::History => {
                if i < self.history.len() {
                    let u = self.history[self.history.len() - 1 - i].url.clone();
                    self.open_new(&u);
                }
            }
            Page::Bookmarks => {
                match self.mark_rows().get(i) {
                    Some(Entry::Mark(i)) => {
                        let u = self.marks[*i].url.clone();
                        self.open_new(&u);
                    }
                    Some(Entry::Folder(i, _)) => self.handle(Ev::MarkDir(self.marks[*i].folder.clone())),
                    Some(Entry::Up) => self.handle(Ev::MarkDir(String::new())),
                    None => {}
                }
            }
            Page::Memory => {
                if i < self.tabs.len() {
                    self.activate(i);
                } else {
                    self.entered_page();
                }
            }
            _ => {}
        }
    }
}

/// Date in the chosen language. `short` uses the compact pattern.
fn date(t: &SYSTEMTIME, short: bool) -> String {
    use windows::Win32::Globalization::{GetDateFormatEx, DATE_LONGDATE, ENUM_DATE_FORMATS_FLAGS};
    let mut b = [0u16; 128];
    let loc = HSTRING::from(lang::code());
    let n = unsafe {
        if short {
            GetDateFormatEx(&loc, ENUM_DATE_FORMATS_FLAGS(0), Some(t), w!("d MMM"), Some(&mut b), None)
        } else {
            GetDateFormatEx(&loc, DATE_LONGDATE, Some(t), None, Some(&mut b), None)
        }
    };
    String::from_utf16_lossy(&b[..(n - 1).max(0) as usize])
}

/// Text of a window control.
fn win_text(h: HWND) -> String {
    let mut buf = [0u16; 2048];
    let n = unsafe { GetWindowTextW(h, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n])
}

fn when(unix: u64) -> String {
    let ticks = (unix + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut loc) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        let _ = FileTimeToSystemTime(&ft, &mut utc);
        let _ = SystemTimeToTzSpecificLocalTime(None, &utc, &mut loc);
    }
    format!("{} {:02}:{:02}", date(&loc, true), loc.wHour, loc.wMinute)
}

thread_local! {
    /// Files waiting for their turn, whether a dialog is already open, and the folder chosen last.
    static SAVES: std::cell::RefCell<(VecDeque<Save>, bool, Option<PathBuf>)> = const { std::cell::RefCell::new((VecDeque::new(), false, None)) };
}

/// Ask where to save, one file at a time: a page can start several downloads at once, and the dialog keeps
/// handling messages while it is open.
fn save_as(first: Save) {
    let busy = SAVES.with_borrow_mut(|s| {
        s.0.push_back(first);
        std::mem::replace(&mut s.1, true)
    });
    if busy {
        return;
    }
    while let Some(it) = SAVES.with_borrow_mut(|s| s.0.pop_front()) {
        let base = APP.with(|a| a.borrow().as_ref().map(|a| a.set.downloads.clone())).unwrap_or_default();
        let start = match &it {
            Save::File(a) => a.path.clone(),
            Save::Media(m, ..) => crate::media::suggested_path(m, &base),
        };
        let last = SAVES.with_borrow(|s| s.2.clone()).filter(|d| d.is_dir());
        let start = last.and_then(|d| Some(d.join(start.file_name()?))).unwrap_or(start);
        // Without a dialog the file goes to the usual folder, as if the option were off. It must never just vanish.
        let to = crate::save_file_as(MAIN.get(), &start, matches!(it, Save::File(_))).unwrap_or_else(|_| {
            Some(match &it {
                Save::File(a) => a.path.clone(),
                Save::Media(m, ..) => crate::media::suggested_path(m, &base),
            })
        });
        if let Some(d) = to.as_ref().and_then(|p| p.parent()) {
            SAVES.with_borrow_mut(|s| s.2 = Some(d.into()));
        }
        match (it, to) {
            (Save::File(a), to) => a.answer(to.as_deref()),
            (Save::Media(mut m, cookie, keep), Some(p)) => {
                m.title = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                m.quality.clear();
                dispatch(Ev::MediaTo(m, cookie, keep, p.parent().map(PathBuf::from).unwrap_or_default()));
            }
            (Save::Media(..), None) => {}
        }
    }
    SAVES.with_borrow_mut(|s| s.1 = false);
}

/// Whether the cursor is over the dragged item once it has traded places with the one that spans `spot`.
fn tab_fits(at: i32, spot: (i32, i32), len: i32, after: bool) -> bool {
    if after { at >= spot.1 - len } else { at < spot.0 + len }
}

/// Open the folder of a file with the file selected.
fn show_file(f: &std::path::Path) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", f.display())).spawn();
}

/// Only what needs a Windows dialog or closes the window; the rest is drawn in `ui`.
fn run_modal(m: Modal) {
    match m {
        Modal::PickImage => {
            if let Some(p) = crate::pick_image(MAIN.get()) {
                dispatch(Ev::PickedImage(p));
            }
        }
        Modal::ImportFile => {
            if let Some(p) = crate::pick_marks(MAIN.get()) {
                dispatch(Ev::Import(p));
            }
        }
        Modal::ImportPass => {
            if let Some(p) = crate::pick_csv(MAIN.get()) {
                dispatch(Ev::PassFile(p));
            }
        }
        Modal::ExportMarks => {
            if let Some(p) = crate::save_marks_as(MAIN.get()) {
                dispatch(Ev::ExportMarks(p));
            }
        }
        Modal::BackupProfile => {
            if let Some(p) = crate::save_backup_as(MAIN.get()) {
                dispatch(Ev::BackupProfile(p));
            }
        }
        Modal::RestoreProfile => {
            if let Some(p) = crate::pick_backup(MAIN.get()) {
                dispatch(Ev::RestoreProfile(p));
            }
        }
        Modal::SaveAs(s) => save_as(s),
        Modal::LoadCrx => {
            if let Some(p) = crate::pick_crx(MAIN.get()) {
                dispatch(Ev::CrxPicked(p));
            }
        }
        Modal::LoadFolder => {
            match crate::pick_folder(MAIN.get(), tr("Pilih folder ekstensi")) {
                Ok(Some(p)) => dispatch(Ev::FolderPicked(p)),
                Ok(None) => {}
                Err(e) => run_modal(Modal::Msg(format!("{}\n\n{e}", tr("Ekstensi tidak bisa dipasang.")))),
            }
        }
        Modal::DownloadDir => {
            if let Ok(Some(p)) = crate::pick_folder(MAIN.get(), tr("Pilih folder unduhan")) {
                dispatch(Ev::DownloadDir(p));
            }
        }
        Modal::Msg(t) => unsafe {
            MessageBoxW(Some(MAIN.get()), &HSTRING::from(t), w!("HYUN"), MB_OK | MB_ICONINFORMATION);
        },
        Modal::Private => {
            let r = std::env::current_exe().and_then(|e| {
                // A private window uses the settings of the profile that opened it.
                let profile = APP.with(|a| a.borrow().as_ref().map(|a| a.current_profile())).unwrap_or_default();
                std::process::Command::new(e).arg("--private").arg(format!("--profile={profile}")).spawn()
            });
            if let Err(e) = r {
                run_modal(Modal::Msg(format!("{}\n\n{e}", tr("Jendela privat gagal dibuka."))));
            }
        }
        Modal::Destroy => {
            crate::note::clear();
            let _ = unsafe { DestroyWindow(MAIN.get()) };
        }
        _ => {}
    }
}

/// Called after the main window has closed.
pub fn release_downloads() {
    crate::media::abandon_all();
    dl::release_after_engine();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefetch_only_for_active_web_tab() {
        let mut session = Session::default();
        assert!(!Startup::opens_web(Some(&session), None));
        assert!(!Startup::opens_web(None, None));
        assert!(Startup::opens_web(None, Some("https://example.org/")));
        for url in ["madify://home", "https://example.org/"] {
            session.tabs.push(SavedTab { url: url.into(), title: String::new(), pinned: false, group: 0 });
        }
        assert!(!Startup::opens_web(Some(&session), None));
        session.active = usize::MAX;
        assert!(Startup::opens_web(Some(&session), None));
        assert!(!Startup::opens_web(Some(&session), Some("madify://history")));
    }

    #[test]
    fn video_budget_follows_watch_navigation_and_never_interrupts_loading() {
        let mut tab = Tab::new(1, "https://www.youtube.com/watch?v=xyz", "", String::new(), None);
        let now = Instant::now();
        let set = Settings { youtube_eco: true, ..Settings::default() };
        assert!(!tab.eco_active(&set, now));
        tab.eco_since = Some(now);
        assert!(!tab.eco_active(&set, now + Duration::from_secs(2)));
        assert!(tab.eco_active(&set, now));
        tab.loading = true;
        assert!(!tab.eco_active(&set, now));
        tab.loading = false;
        tab.pip = true;
        assert!(!tab.eco_active(&set, now));
        tab.pip = false;
        tab.tidy = 2;
        assert!(!tab.eco_active(&set, now));
        tab.tidy = 0;
        for url in ["https://www.youtube.com/", "https://youtube.com.evil.test/watch?v=x", "https://example.com/watch", "https://youtube.com/watchlist"] {
            tab.url = url.into();
            assert!(!tab.eco_active(&set, now));
        }
        tab.url = "https://m.youtube.com/watch?v=abc".into();
        assert!(tab.eco_active(&set, now));
        assert!(!Settings::default().youtube_eco);
    }

    #[test]
    fn all_sites_eco_is_scoped_and_cancels_on_reactivation() {
        let mut tab = Tab::new(1, "http://localhost:5000/", "", String::new(), None);
        let mut set = Settings { web_eco: true, ..Settings::default() };
        let now = Instant::now();
        tab.eco_since = Some(now);
        assert!(!tab.eco_active(&Settings::default(), now));
        assert!(tab.eco_active(&set, now));
        tab.url = "https://news.example.org/".into();
        assert!(tab.eco_active(&set, now));
        tab.downloads = 1;
        assert!(!tab.eco_active(&set, now));
        tab.downloads = 0;
        tab.translating = true;
        assert!(!tab.eco_active(&set, now));
        tab.translating = false;
        set.awake.push("example.org".into());
        assert!(!tab.eco_active(&set, now));
        set.awake.clear();
        tab.seen = now + Duration::from_millis(100);
        assert!(!tab.eco_active(&set, tab.seen));
        for url in ["file:///a", "about:blank", "chrome-extension://id/", "madify://home"] {
            tab.url = url.into();
            assert!(!tab.eco_allowed(&set));
        }
    }

    #[test]
    fn heap_callback_is_scoped_to_the_same_visible_document() {
        let mut t = Tab::new(1, "https://example.org/", "", String::new(), None);
        let set = Settings { web_eco: true, ..Settings::default() };
        let start = Instant::now();
        let done = start + Duration::from_millis(50);
        t.tidied = Some(start);
        t.after_collection(&set, start, done, true);
        assert!(t.eco_since.is_none());
        t.shown = true;
        t.after_collection(&set, done, done, true);
        assert!(t.eco_since.is_none());
        t.after_collection(&set, start, start + Duration::from_secs(3), true);
        assert!(t.eco_since.is_none());
        t.after_collection(&set, start, done, true);
        assert!(t.eco_active(&set, done));
        t.eco_since = None;
        t.seen = done;
        t.after_collection(&set, start, done, true);
        assert!(t.eco_since.is_none());
        assert!(t.needs_reclaim(&set, done + Duration::from_secs(91), 90));
    }

    #[test]
    fn session_comparison_detects_content_and_tab_metadata_changes() {
        let mut t = Tab::new(1, "https://example.org/", "Title", String::new(), None);
        let saved = store::SavedTab { url: t.url.clone(), title: t.title.clone(), pinned: false, group: 0 };
        assert!(t.matches_saved(&saved));
        t.pinned = true;
        assert!(!t.matches_saved(&saved));
        t.pinned = false;
        t.group = 1;
        assert!(!t.matches_saved(&saved));
        t.group = 0;
        t.title.push('!');
        assert!(!t.matches_saved(&saved));
        t.title.pop();
        t.url.push('a');
        assert!(!t.matches_saved(&saved));
        let home = Tab::new(2, "madify://home", "", String::new(), None);
        assert_eq!(home.session_url(), "madify://home");
    }

    #[test]
    fn pressure_cleanup_skips_playback_even_when_youtube_is_muted() {
        let mut t = Tab::new(1, "https://example.org/", "", String::new(), None);
        assert!(!t.media_active());
        t.audio = true;
        assert!(t.media_active());
        t.audio = false;
        t.url = "https://www.youtube.com/watch?v=xyz".into();
        assert!(t.media_active());
        t.url = "https://www.youtube.com/".into();
        assert!(!t.media_active());
    }

    #[test]
    fn interrupted_trim_resumes_once_and_expires_on_tab_switch_or_timeout() {
        let mut t = Tab::new(1, "https://example.org/", "", String::new(), None);
        let set = Settings { web_eco: true, ..Settings::default() };
        let start = Instant::now();
        t.shown = true;
        t.tidied = Some(start);
        let tick = start + Duration::from_secs(5);
        t.after_collection(&set, start, start, false);
        t.finish_pending_trim(&set, tick, false);
        assert!(t.trim_pending && t.eco_since.is_none());
        t.finish_pending_trim(&set, tick, true);
        assert!(!t.trim_pending && t.eco_active(&set, tick));
        t.finish_pending_trim(&set, tick + Duration::from_secs(5), true);
        assert_eq!(t.eco_since, Some(tick));
        t.eco_since = None;
        t.after_collection(&set, start, start, false);
        t.finish_pending_trim(&set, start + Duration::from_secs(21), true);
        assert!(!t.trim_pending && t.eco_since.is_none());
        t.after_collection(&set, start, start, false);
        t.seen = tick;
        t.finish_pending_trim(&set, tick, true);
        assert!(!t.trim_pending && t.eco_since.is_none());
    }

    #[test]
    fn video_trim_is_idle_only_bounded_and_cancelled_on_change() {
        let set = Settings { web_eco: true, eco_mode: crate::sysmem::EcoMode::Balanced, ..Settings::default() };
        let normal = crate::sysmem::AdaptivePolicy::compute(
            crate::sysmem::EcoMode::Balanced, crate::sysmem::PressureTier::Normal, crate::sysmem::SystemHealth::default(), 2, 200, 30, 0,
        );
        let abundant = crate::sysmem::AdaptivePolicy::compute(
            crate::sysmem::EcoMode::Balanced, crate::sysmem::PressureTier::Abundant, crate::sysmem::SystemHealth::default(), 2, 200, 30, 0,
        );
        let mut t = Tab::new(1, "https://www.youtube.com/watch?v=test", "", String::new(), None);
        let start = Instant::now();
        let at = |sec| start + Duration::from_secs(sec);
        t.shown = true;
        t.tidied = Some(start);
        t.after_collection(&set, start, start, true);
        assert!(!t.finish_video_startup(&set, at(4), 240, true, &normal));
        assert!(!t.finish_video_startup(&set, at(8), 230, true, &normal));
        assert!(!t.finish_video_startup(&set, at(12), 290, false, &normal));
        assert_eq!(t.eco_since, Some(start));
        assert!(t.finish_video_startup(&set, at(15), 290, true, &normal));
        assert_eq!(t.eco_since, Some(at(15)));
        // Steady-state cooldown in Normal tier (34s): must not re-trigger early.
        assert!(!t.finish_video_startup(&set, at(20), 250, true, &normal));
        assert!(!t.finish_video_startup(&set, at(48), 340, true, &normal));
        assert_eq!(t.eco_since, Some(at(15)));
        // After 34s cooldown and >= 34 MiB rebound while idle, triggers one gentle trim.
        assert!(t.finish_video_startup(&set, at(49), 340, true, &normal));
        assert_eq!(t.eco_since, Some(at(49)));
        // Abundant tier enforces 42s cooldown and >= 275 MiB floor to avoid sawtooth faults.
        assert!(!t.finish_video_startup(&set, at(54), 240, true, &abundant));
        assert!(!t.finish_video_startup(&set, at(90), 340, true, &abundant));
        assert!(t.finish_video_startup(&set, at(91), 340, true, &abundant));
        for reason in 0..4 {
            t.seen = start;
            t.pip = false;
            t.downloads = 0;
            t.url = "https://www.youtube.com/watch?v=test".into();
            t.after_collection(&set, start, start, true);
            t.finish_video_startup(&set, at(4), 220, true, &normal);
            match reason {
                0 => t.seen = at(5),
                1 => t.pip = true,
                2 => t.downloads = 1,
                _ => t.url = "https://example.org/".into(),
            }
            assert!(!t.finish_video_startup(&set, at(10), 390, true, &normal));
            assert!(t.video_floor_mb.is_none());
            assert_eq!(t.eco_since, Some(start));
        }
    }

    #[test]
    fn video_gets_post_load_trim_but_no_pressure_cleanup() {
        let mut t = Tab::new(1, "https://www.youtube.com/watch?v=test", "", String::new(), None);
        let set = Settings { web_eco: true, ..Settings::default() };
        let start = Instant::now();
        let done = start + Duration::from_millis(50);
        t.shown = true;
        t.tidied = Some(start);
        t.after_collection(&set, start, done, true);
        assert!(t.eco_active(&set, done));
        assert!(!t.eco_active(&set, done + Duration::from_secs(2)));
        assert!(!t.needs_reclaim(&set, start + Duration::from_secs(100), 90));
        t.eco_since = None;
        t.pip = true;
        t.after_collection(&set, start, done, true);
        assert!(t.eco_since.is_none());
    }

    #[test]
    fn pressure_cleanup_respects_cooldown_and_media() {
        let mut t = Tab::new(1, "https://example.org/", "", String::new(), None);
        let set = Settings { web_eco: true, ..Settings::default() };
        let now = Instant::now();
        t.tidied = Some(now);
        t.shown = true;
        let due = now + Duration::from_secs(90);
        assert!(!t.needs_reclaim(&set, now, 90));
        assert!(t.needs_reclaim(&set, due, 90));
        t.audio = true;
        assert!(!t.needs_reclaim(&set, due, 90));
        t.audio = false;
        t.pip = true;
        assert!(!t.needs_reclaim(&set, due, 90));
        t.pip = false;
        t.tidied = Some(due);
        assert!(!t.needs_reclaim(&set, due, 90));
    }

    #[test]
    fn address_bar_draft_is_stored_per_tab_and_clears_when_matching_url() {
        let mut home = Tab::new(1, "madify://home", "", String::new(), None);
        assert_eq!(home.display_address(), "");
        home.set_draft_url("hfgdhfg");
        assert_eq!(home.display_address(), "hfgdhfg");
        home.set_draft_url("");
        assert_eq!(home.draft_url, None);

        let mut web = Tab::new(2, "https://example.com/", "Example", String::new(), None);
        assert_eq!(web.display_address(), "https://example.com/");
        web.set_draft_url("rust lang");
        assert_eq!(web.display_address(), "rust lang");
        web.set_draft_url("https://example.com/");
        assert_eq!(web.draft_url, None);
    }

    #[test]
    fn p0_protected_tabs_are_never_suspended_or_discarded() {
        let mut tab = Tab::new(1, "https://docs.example.com/edit", "", String::new(), None);
        assert!(tab.can_suspend(&[]) && tab.can_discard(&[]));
        // Dirty form / contenteditable / email draft on main frame: never suspend, never discard.
        tab.apply_protect(crate::sysmem::TabProtect::from_mask(crate::sysmem::TabProtect::DIRTY), None);
        assert!(!tab.can_suspend(&[]) && !tab.can_discard(&[]));
        tab.apply_protect(crate::sysmem::TabProtect::default(), None);
        // Independent per-iframe tracking: two iframes (fid=10 call, fid=20 dirty).
        tab.apply_protect(crate::sysmem::TabProtect::from_mask(crate::sysmem::TabProtect::CALL), Some(10));
        tab.apply_protect(crate::sysmem::TabProtect::from_mask(crate::sysmem::TabProtect::DIRTY), Some(20));
        // Main frame sending mask 0 must NOT overwrite either iframe.
        tab.apply_protect(crate::sysmem::TabProtect::default(), None);
        assert!(!tab.can_suspend(&[]) && tab.protect().call && tab.protect().dirty);
        // Ending call in iframe 10 clears CALL immediately while preserving iframe 20's DIRTY.
        tab.apply_protect(crate::sysmem::TabProtect::default(), Some(10));
        assert!(!tab.protect().call && tab.protect().dirty && !tab.can_suspend(&[]));
        // Destroying/navigating iframe 20 releases protection immediately without main-frame nav.
        tab.apply_protect(crate::sysmem::TabProtect::default(), Some(20));
        assert!(tab.can_suspend(&[]) && tab.can_discard(&[]));
        // File upload in progress: never suspend, never discard, never eco-trim.
        tab.apply_protect(crate::sysmem::TabProtect::from_mask(crate::sysmem::TabProtect::UPLOADING), None);
        let set = Settings { web_eco: true, ..Settings::default() };
        assert!(!tab.can_suspend(&[]) && !tab.can_discard(&[]) && !tab.eco_allowed(&set));
        tab.clear_protect();
        // Active WebRTC / camera / microphone call: never suspend, never discard, never eco-trim.
        tab.apply_protect(crate::sysmem::TabProtect::from_mask(crate::sysmem::TabProtect::CALL), Some(30));
        assert!(!tab.can_suspend(&[]) && !tab.can_discard(&[]) && !tab.eco_allowed(&set) && tab.media_active());
        tab.clear_protect();
        // Active video playback (even muted): never discard, media_active true.
        tab.apply_protect(crate::sysmem::TabProtect::from_mask(crate::sysmem::TabProtect::VIDEO), None);
        assert!(!tab.can_discard(&[]) && tab.media_active());
        tab.clear_protect();
        // Tidying lock expires cleanly after 10s so a dropped CDP callback cannot wedge a tab.
        let now = Instant::now();
        tab.tidying = Some(now);
        assert!(tab.tidy_in_flight(now + Duration::from_secs(5)));
        assert!(!tab.tidy_in_flight(now + Duration::from_secs(11)));
        // Exception site / pinned / audio / PiP / download / loading: all protected.
        assert!(!tab.can_suspend(&["example.com".into()]) && !tab.can_discard(&["example.com".into()]));
    }

    #[test]
    fn only_idle_background_tabs_reduce_memory() {
        let mut tab = Tab::new(1, "https://news.example.com/", "", String::new(), None);
        assert!(tab.idle_candidate(&[]));
        assert!(!tab.idle_candidate(&["example.com".into()]));
        assert!(tab.idle_candidate(&["other.com".into()]));
        for field in [
            |t: &mut Tab| t.shown = true,
            |t: &mut Tab| t.pinned = true,
            |t: &mut Tab| t.audio = true,
            |t: &mut Tab| t.pip = true,
            |t: &mut Tab| t.loading = true,
            |t: &mut Tab| t.downloads = 1,
        ] {
            field(&mut tab);
            assert!(!tab.idle_candidate(&[]));
            tab = Tab::new(1, "https://news.example.com/", "", String::new(), None);
        }
    }

    #[test]
    fn halaman_internal() {
        assert!(Page::from_url("madify://HISTORY/") == Page::History);
        assert!(Page::from_url("madify://pengaturan") == Page::Settings);
        for (page, saved, _, visible) in Page::INTERNAL {
            assert_eq!(store::resolve(visible, ""), saved);
            let tab = Tab::new(1, saved, "", String::new(), None);
            assert!(tab.page == page);
            if page != Page::Home { assert_eq!(tab.address(), visible); }
            assert_eq!(tab.session_url(), saved);
        }
        assert!(Page::from_url("madify://ngawur") == Page::Home);
        assert_eq!(cr(0x112233).0, 0x332211);
    }

    #[test]
    fn mini_mode_opacity_and_track_size_behave_cleanly() {
        assert_eq!(next_mini_alpha(255), 217);
        assert_eq!(next_mini_alpha(217), 166);
        assert_eq!(next_mini_alpha(166), 255);
        assert_eq!(mini_zoom_for(240), 0.55);
        assert_eq!(mini_zoom_for(340), 0.65);
        assert_eq!(mini_zoom_for(420), 0.78);
        assert_eq!(mini_zoom_for(520), 0.90);
        assert_eq!(mini_zoom_for(800), 1.0);
        MINI_FLAG.set(false);
        assert_eq!(min_track_size(), (480, 360));
        MINI_FLAG.set(true);
        assert_eq!(min_track_size(), (220, 160));
        MINI_FLAG.set(false);
    }
}
