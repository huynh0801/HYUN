//! The web engine: Windows' built-in WebView2, controlled through COM. Callbacks here never touch the application
//! state directly; everything goes through `post`.
use crate::app::{key_to_cmd, post, Cmd, Ev, ExtEv};
use crate::gfx::Image;
use crate::keys;
use crate::store::{host_of, is_ad_script, is_blocked, AD_SCRIPTS, BLOCKED};
use std::cell::Cell;
use std::path::PathBuf;
use std::path::Path;
use windows::Win32::System::Com::IStream;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::*;
use windows::core::{Interface, BOOL, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, E_POINTER, HWND, RECT};
use windows::Win32::System::ProcessStatus::*;
use windows::Win32::System::Threading::*;

thread_local! {
    pub static ADBLOCK: Cell<bool> = const { Cell::new(true) };
    /// Activated automatically if WebView2 DNR extension registration fails after retry,
    /// enabling full in-memory EasyList/EasyPrivacy domain filtering (`hosts.txt`).
    pub static DNR_FALLBACK: Cell<bool> = const { Cell::new(false) };
    /// Dark theme, and the background color before the first page appears.
    pub static LOOK: Cell<(bool, u32)> = const { Cell::new((true, 0)) };
    /// Media waits for the user to touch the page (see `STILL_JS`).
    pub static STILL: Cell<bool> = const { Cell::new(false) };
    /// Every download waits until the user has chosen where to save it.
    pub static ASK: Cell<bool> = const { Cell::new(false) };
    /// Sites without a dark mode are darkened.
    pub static NIGHT: Cell<bool> = const { Cell::new(false) };
    /// Work Mini Mode is active: compact CSS is applied to YouTube / TikTok pages.
    pub static MINI_MODE: Cell<bool> = const { Cell::new(false) };
    /// Target language for translation, and whether quick translation of selected text is on.
    static TR_CFG: std::cell::RefCell<(String, bool)> = const { std::cell::RefCell::new((String::new(), false)) };
    static DNS_ON: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    pub static BLOCK_COUNT: Cell<u64> = const { Cell::new(0) };
}

pub fn set_translate_cfg(lang: &str, quick: bool) {
    TR_CFG.with(|c| *c.borrow_mut() = (lang.into(), quick));
}

/// Tab number of an extension's small window, which is not a tab.
pub const POP_ID: u64 = u64::MAX;

pub type Env = ICoreWebView2Environment;
type Res<T> = windows::core::Result<T>;

fn read(f: impl FnOnce(*mut PWSTR) -> Res<()>) -> String {
    let mut p = PWSTR::null();
    if f(&mut p).is_ok() {
        take_pwstr(p)
    } else {
        String::new()
    }
}

fn flag(f: impl FnOnce(*mut BOOL) -> Res<()>) -> bool {
    let mut b = BOOL(0);
    f(&mut b).is_ok() && b.as_bool()
}

/// The entire content of an IStream, for saving site logos to disk.
pub fn stream_bytes(s: &IStream) -> Vec<u8> {
    let mut out = Vec::new();
    unsafe {
        let _ = s.Seek(0, windows::Win32::System::Com::STREAM_SEEK_SET, None);
        let mut buf = [0u8; 8192];
        loop {
            let mut got = 0u32;
            let _ = s.Read(buf.as_mut_ptr() as *mut core::ffi::c_void, buf.len() as u32, Some(&mut got));
            if got == 0 || out.len() > 2_000_000 {
                break;
            }
            out.extend_from_slice(&buf[..got as usize]);
        }
    }
    out
}

/// Only read ahead. Profile changes, locking and WebView2 creation stay on the UI thread.
type PendingRead = std::thread::JoinHandle<Option<(std::time::SystemTime, Vec<u8>)>>;

#[derive(Default)]
pub struct ProfileReads {
    state: Option<PendingRead>,
    prefs: Option<PendingRead>,
}

impl ProfileReads {
    pub fn start(dir: &Path) -> Self {
        let root = dir.join("mesin").join("EBWebView");
        let read = |path: PathBuf| std::thread::Builder::new().spawn(move || {
            let modified = path.metadata().ok()?.modified().ok()?;
            Some((modified, std::fs::read(path).ok()?))
        }).ok();
        Self {
            state: read(root.join("Local State")),
            prefs: if root.join("lockfile").exists() { None } else { read(root.join("Default").join("Preferences")) },
        }
    }
}

fn read_profile(file: &Path, pending: Option<PendingRead>) -> std::io::Result<Vec<u8>> {
    if let Some((modified, bytes)) = pending.and_then(|p| p.join().ok().flatten()) {
        if file.metadata().is_ok_and(|m| m.len() == bytes.len() as u64 && m.modified().ok() == Some(modified)) {
            return Ok(bytes);
        }
    }
    std::fs::read(file)
}

#[test]
fn stale_profile_snapshot_is_ignored() {
    let path = std::env::temp_dir().join(format!("hyun-prefs-{}.tmp", std::process::id()));
    let mut file = std::fs::File::create_new(&path).unwrap();
    std::io::Write::write_all(&mut file, b"new").unwrap();
    drop(file);
    let pending = std::thread::spawn(|| Some((std::time::UNIX_EPOCH, b"old".to_vec())));
    let result = read_profile(&path, Some(pending));
    std::fs::remove_file(path).unwrap();
    assert_eq!(result.unwrap(), b"new");
}

/// The engine reads the DNS choice from its "Local State" file at startup, so it is written before that. The file
/// is only touched when the choice really changed and the old engine has completely stopped.
fn write_dns(root: &Path, url: &str, state: Option<PendingRead>) -> bool {
    let file = root.join("Local State");
    let old: Option<serde_json::Value> = read_profile(&file, state).ok().and_then(|b| serde_json::from_slice(&b).ok());
    if old.is_none() && url.is_empty() {
        return true;
    }
    let want = serde_json::json!({ "mode": if url.is_empty() { "automatic" } else { "secure" }, "templates": url });
    let now = old.as_ref().and_then(|v| v.get("dns_over_https"));
    if now == Some(&want) || now.is_none() && url.is_empty() {
        return true;
    }
    let end = std::time::Instant::now() + std::time::Duration::from_secs(4);
    while root.join("lockfile").exists() {
        if std::time::Instant::now() > end {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    // Read again: an engine that just stopped may have written its last state.
    let mut v: serde_json::Value =
        std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| serde_json::json!({}));
    let Some(o) = v.as_object_mut() else { return false };
    o.insert("dns_over_https".into(), want);
    let tmp = root.join("Local State.madify");
    std::fs::create_dir_all(root).is_ok() && std::fs::write(&tmp, v.to_string()).is_ok() && std::fs::rename(&tmp, &file).is_ok()
}

/// The DoH address used by the running engine.
pub fn dns_active() -> String {
    DNS_ON.with(|d| d.borrow().clone())
}

/// Title and explanation for a page that could not be opened. None when the navigation was merely canceled (for
/// example because it became a download) or the site sent its own error page.
pub fn why_failed(code: i32) -> Option<(&'static str, &'static str)> {
    match COREWEBVIEW2_WEB_ERROR_STATUS(code) {
        COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED => Some(("Alamat ini tidak ditemukan", "Periksa ejaannya, koneksi internet, atau pilihan DNS")),
        COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT => Some(("Situs ini terlalu lama menjawab", "Coba lagi sebentar lagi")),
        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CLIENT_CERTIFICATE_CONTAINS_ERRORS
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID => Some(("Koneksi ke situs ini tidak aman", "Sertifikatnya bermasalah, jadi HYUN tidak membukanya")),
        COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE
        | COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET
        | COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT
        | COREWEBVIEW2_WEB_ERROR_STATUS_REDIRECT_FAILED
        | COREWEBVIEW2_WEB_ERROR_STATUS_UNEXPECTED_ERROR => Some(("Situs ini tidak bisa dihubungi", "Periksa koneksi internet, lalu coba lagi")),
        _ => None,
    }
}

/// `grab`: id of the extension allowed to capture tab audio, or empty. The engine accepts only one.
/// `lean`: do not store the web cache on disk. `soft`: draw without the graphics card.
pub fn create_env(dir: &Path, dns: &str, grab: &str, lean: bool, soft: bool, profile: Option<ProfileReads>) -> Res<()> {
    let root = dir.join("mesin").join("EBWebView");
    let ProfileReads { state, prefs } = profile.unwrap_or_default();
    if write_dns(&root, dns, state) {
        DNS_ON.with(|d| *d.borrow_mut() = dns.into());
    }
    crate::inspeksi::prepare(&root, |file| read_profile(file, prefs));
    let opts = CoreWebView2EnvironmentOptions::default();
    unsafe {
        // The disk cache is limited to 100 MB; tabs from the same site share one process.
        // BackForwardCache: Back/Forward shows a page still intact in memory, without reloading.
        // Engine limits adapt at environment creation time to the host's physical RAM and CPU cores.
        // Never disable component updates, background networking, sandbox, or site isolation.
        let prof = crate::sysmem::EngineProfile::for_system(crate::sysmem::SystemHealth::sample());
        let mut args = format!(
            "--process-per-site --mse-video-buffer-size-limit-mb={} --mse-audio-buffer-size-limit-mb={} --num-raster-threads={} --disable-domain-reliability --no-pings --disable-features=msWebOOUI,msPdfOOUI,SpareRendererForSitePerProcess,MediaRouter,OptimizationHints,OptimizationGuideModelDownloading --enable-features=BackForwardCache,BackForwardCacheSize:cache_size/{}/foreground_cache_size/{},BackForwardCacheTimeToLiveControl:time_to_live_seconds/{}",
            prof.mse_video_mb, prof.mse_audio_mb, prof.raster_threads, prof.bfcache_size, prof.bfcache_size, prof.bfcache_ttl_secs
        );
        if let Ok(extra) = std::env::var("MADIFY_ARGS") {
            args = extra; // for comparing engine settings
        }
        // A size of 1 byte: nothing fits, so only the memory cache remains.
        args.push_str(if lean { " --disk-cache-size=1 --media-cache-size=1 --disable-gpu-shader-disk-cache" } else { " --disk-cache-size=104857600" });
        if soft {
            args.push_str(" --disable-gpu");
        }
        if !grab.is_empty() {
            args.push_str(&format!(" --allowlisted-extension-id={grab}"));
        }
        opts.set_additional_browser_arguments(args);
        opts.set_language(crate::lang::code().into());
        opts.set_scroll_bar_style(COREWEBVIEW2_SCROLLBAR_STYLE_FLUENT_OVERLAY);
        opts.set_are_browser_extensions_enabled(true);
        let opts: ICoreWebView2EnvironmentOptions = opts.into();
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            &HSTRING::from(dir.join("mesin").as_path()),
            &opts,
            &CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(|hr, env| {
                post(Ev::EnvReady(hr.and_then(|_| env.ok_or_else(|| E_POINTER.into()))));
                Ok(())
            })),
        )
    }
}

pub fn create_view(env: &Env, hwnd: HWND, id: u64, private: bool) -> Res<()> {
    let done = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |hr, c| {
        post(Ev::ViewReady(id, hr.and_then(|_| c.ok_or_else(|| E_POINTER.into()))));
        Ok(())
    }));
    unsafe {
        let env10: ICoreWebView2Environment10 = env.cast()?;
        let opts = env10.CreateCoreWebView2ControllerOptions()?;
        opts.SetIsInPrivateModeEnabled(private)?;
        env10.CreateCoreWebView2ControllerWithOptions(hwnd, &opts, &done)
    }
}

/// A download held back until the user has chosen where to save it.
pub struct DlAsk {
    tab: u64,
    args: ICoreWebView2DownloadStartingEventArgs,
    hold: ICoreWebView2Deferral,
    op: ICoreWebView2DownloadOperation,
    /// The name and folder suggested by the engine.
    pub path: PathBuf,
}

impl DlAsk {
    /// Start the download at `to`, or cancel it.
    pub fn answer(self, to: Option<&Path>) {
        unsafe {
            let ok = match to {
                Some(p) => {
                    // When the engine refuses this location, it keeps its own: the usual download folder.
                    let _ = self.args.SetResultFilePath(&HSTRING::from(p));
                    dl_begin(self.tab, &self.op)
                }
                None => self.args.SetCancel(true),
            };
            if ok.is_err() {
                let _ = self.args.SetCancel(true);
            }
            let _ = self.hold.Complete();
        }
    }
}

/// Report a new download, and later whether it is still running.
fn dl_begin(id: u64, op: &ICoreWebView2DownloadOperation) -> Res<()> {
    post(Ev::Download(id, 1));
    post(Ev::DlNew(id, op.clone()));
    let running = Cell::new(true);
    let changed = StateChangedEventHandler::create(Box::new(move |op, _| {
        let mut s = COREWEBVIEW2_DOWNLOAD_STATE::default();
        if let Some(op) = op {
            unsafe { op.State(&mut s)? };
        }
        let now = s == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS;
        if running.replace(now) != now {
            post(Ev::Download(id, if now { 1 } else { -1 }));
        }
        Ok(())
    }));
    unsafe { op.add_StateChanged(&changed, &mut 0) }
}

/// Call a DevTools command on the page, or in the frame `session` when it is not empty.
fn devtools(web: &ICoreWebView2, session: &str, method: &str, args: serde_json::Value, then: impl FnOnce(Option<serde_json::Value>) + 'static) {
    let then = Cell::new(Some(then));
    let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |hr, r| {
        if let Some(f) = then.take() {
            f(hr.ok().and_then(|_| serde_json::from_str(&r).ok()));
        }
        Ok(())
    }));
    let (method, args) = (HSTRING::from(method), HSTRING::from(args.to_string()));
    let _ = unsafe {
        match web.cast::<ICoreWebView2_11>() {
            Ok(w) if !session.is_empty() => w.CallDevToolsProtocolMethodForSession(&HSTRING::from(session), &method, &args, &done),
            _ => web.CallDevToolsProtocolMethod(&method, &args, &done),
        }
    };
}

/// Name of the function used by `assets/skrip.js`.
const RUN: &str = "madifyJalan";
const READY: &str = "https://madify.invalid/siap";

fn bind_scripts(web: &ICoreWebView2, session: &str, names: &[String]) {
    for n in names {
        devtools(web, session, "Runtime.addBinding", serde_json::json!({ "name": RUN, "executionContextName": n }), |_| ());
    }
}

/// Report frames from other sites that appear inside `session`.
fn watch_frames(web: &ICoreWebView2, session: &str) {
    let args = serde_json::json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true, "filter": [{ "type": "iframe" }] });
    devtools(web, session, "Target.setAutoAttach", args, |_| ());
}

/// Name of the function through which a site's background worker hands over its notifications.
const TELL: &str = "madifyKabar";

/// A site's background worker, reached through its DevTools session.
#[derive(Clone)]
pub struct Worker {
    web: ICoreWebView2,
    session: String,
    pub origin: String,
}

impl Worker {
    /// The user clicked or closed the notification `key`.
    pub fn answer(&self, key: &str, clicked: bool) {
        let js = format!("self.__madify&&__madify({},{clicked})", serde_json::Value::from(key));
        devtools(&self.web, &self.session, "Runtime.evaluate", serde_json::json!({ "expression": js }), |_| ());
    }
}

/// Runs in the worker of a site that may show notifications: the engine would draw those itself, in a small window that
/// Windows knows nothing about.
const WORKER_JS: &str = r#"(()=>{if(self.__madify||!self.ServiceWorkerRegistration||!self.madifyKabar)return;const P=ServiceWorkerRegistration.prototype,
list=P.getNotifications,mine=new Map,say=madifyKabar;delete self.madifyKabar;let n=0;const send=o=>say(JSON.stringify(o));let until=0;
if(self.WindowClient){const f=WindowClient.prototype.focus;WindowClient.prototype.focus=function(){return Date.now()<until?Promise.resolve(this):f.apply(this,arguments)}}
Object.defineProperty(self,'__madify',{value:(k,clicked)=>{const note=mine.get(k);if(!note)return;mine.delete(k);until=Date.now()+3000;
const e=new ExtendableEvent(clicked?'notificationclick':'notificationclose');
Object.defineProperties(e,{notification:{value:note},action:{value:''},reply:{value:null},waitUntil:{value:p=>{Promise.resolve(p).catch(()=>{})}}});self.dispatchEvent(e)}});
P.showNotification=function showNotification(title,o){if(!arguments.length)return Promise.reject(new TypeError('1 argument required, but only 0 present.'));
if(Notification.permission!=='granted')return Promise.reject(new TypeError('No notification permission has been granted for this origin.'));
o=o||{};const k=Date.now()+'-'+ ++n,s=v=>v===undefined?'':String(v),tag=s(o.tag);
if(tag)for(const [i,m] of mine)if(m.tag===tag)mine.delete(i);
const note={title:String(title),body:s(o.body),tag,icon:s(o.icon),image:s(o.image),badge:s(o.badge),lang:s(o.lang),dir:s(o.dir)||'auto',data:o.data===undefined?null:o.data,
silent:!!o.silent,renotify:!!o.renotify,requireInteraction:!!o.requireInteraction,timestamp:o.timestamp||Date.now(),actions:[],close(){if(mine.delete(k))send({shut:k})}};
mine.set(k,note);send({key:k,title:note.title,body:note.body,tag,silent:note.silent});return Promise.resolve()};
P.getNotifications=async function getNotifications(f){const all=await list.apply(this,arguments);return all.concat([...mine.values()].filter(m=>!f||!f.tag||m.tag===f.tag))}})()"#;

/// The page left Ctrl+S alone; open the dialog if the key really was pressed just now.
fn save_asked(msg: &str, saving: &std::cell::Cell<Option<std::time::Instant>>) {
    if msg.len() < 40 && msg.contains("\"__madify_save\"") && saving.take().is_some_and(|t| t.elapsed().as_secs() < 3) {
        post(Ev::Cmd(Cmd::SavePage));
    }
}

/// A website waiting for permission to show notifications. Dropped without an answer, it is refused this once.
pub struct NoteAsk {
    args: ICoreWebView2PermissionRequestedEventArgs,
    hold: ICoreWebView2Deferral,
}

impl NoteAsk {
    pub fn allow(&self) {
        unsafe {
            let _ = self.args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW);
            // Remembered in the profile, where `forget_notes` can find it again.
            if let Ok(a) = self.args.cast::<ICoreWebView2PermissionRequestedEventArgs3>() {
                let _ = a.SetSavesInProfile(true);
            }
        }
    }
}

impl Drop for NoteAsk {
    fn drop(&mut self) {
        let _ = unsafe { self.hold.Complete() };
    }
}

/// One entry of the page's right-click menu as the web engine offers it. An empty label is a separator.
pub struct PageItem {
    pub name: String,
    pub label: String,
    pub id: i32,
    pub live: bool,
    pub on: bool,
    pub more: Vec<PageItem>,
}

/// The engine waiting for a choice from the right-click menu. Dropped without one, nothing happens on the page.
pub struct PageAsk {
    args: ICoreWebView2ContextMenuRequestedEventArgs,
    hold: ICoreWebView2Deferral,
}

impl PageAsk {
    pub fn pick(&self, id: i32) {
        let _ = unsafe { self.args.SetSelectedCommandId(id) };
    }
}

impl Drop for PageAsk {
    fn drop(&mut self) {
        let _ = unsafe { self.hold.Complete() };
    }
}

/// `at` is relative to the page; `link` and `text` are what was clicked, empty when there is none.
pub struct PageMenu {
    pub ask: std::rc::Rc<PageAsk>,
    pub items: Vec<PageItem>,
    pub at: windows::Win32::Foundation::POINT,
    pub link: String,
    pub text: String,
}

unsafe fn page_items(all: &ICoreWebView2ContextMenuItemCollection) -> Res<Vec<PageItem>> {
    let mut n = 0;
    all.Count(&mut n)?;
    let mut out = Vec::new();
    for i in 0..n {
        let it = all.GetValueAtIndex(i)?;
        let (mut kind, mut id) = (COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND::default(), 0);
        it.Kind(&mut kind)?;
        it.CommandId(&mut id)?;
        let bar = kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SEPARATOR;
        out.push(PageItem {
            name: read(|p| it.Name(p)).into(),
            // `&` marks the letter to press and is not shown.
            label: if bar { String::new() } else { String::from(read(|p| it.Label(p))).replace("&&", "\0").replace('&', "").replace('\0', "&") },
            id,
            live: flag(|p| it.IsEnabled(p)),
            on: flag(|p| it.IsChecked(p)),
            more: if kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SUBMENU { page_items(&it.Children()?)? } else { Vec::new() },
        });
    }
    Ok(out)
}

/// The page's own `document` for each isolated world that runs scripts, by DevTools session and world.
type Docs = std::rc::Rc<std::cell::RefCell<std::collections::HashMap<(String, i64), Doc>>>;

enum Doc {
    /// Still being looked up. The scripts wait here in order: number and text.
    Wait(Vec<(i64, String)>),
    Ready(String),
}

/// Run script text sent by `assets/skrip.js`: in the sender's isolated world, or on the page in the same frame.
/// Everything is bound to the sender's context, so a script never strays into a page opened afterwards.
/// Every answer from the page has to wait while the page is busy loading, so the page is asked as little as possible:
/// scripts that hook into a site must run early.
fn run_script(web: &ICoreWebView2, session: String, v: &serde_json::Value, docs: &Docs) {
    use serde_json::json;
    let (Some(ctx), Some(raw)) = (v["executionContextId"].as_i64().filter(|_| v["name"] == RUN), v["payload"].as_str()) else { return };
    let ask: serde_json::Value = serde_json::from_str(raw).unwrap_or_default();
    let (Some(id), Some(code)) = (ask["id"].as_i64(), ask["code"].as_str().map(String::from)) else { return };
    if ask["main"] != true {
        let args = json!({ "expression": code, "contextId": ctx });
        return run_in(web, &session, ctx, id, "Runtime.evaluate", args);
    }
    let key = (session.clone(), ctx);
    let mut all = docs.borrow_mut();
    // The engine reuses world numbers in a new process, so a new world must not find the page of an old one.
    if ask["first"] == true {
        if all.len() > 200 {
            all.retain(|_, d| matches!(d, Doc::Wait(_)));
        }
        all.remove(&key);
    }
    match all.get_mut(&key) {
        Some(Doc::Ready(o)) => return run_on_page(web, &session, ctx, id, o, &code),
        Some(Doc::Wait(l)) => return l.push((id, code)),
        None => all.insert(key.clone(), Doc::Wait(vec![(id, code)])),
    };
    drop(all);
    // From `document` in the isolated world to the same `document` in the page's world.
    let (w, s, docs) = (web.clone(), session.clone(), docs.clone());
    let found = move |o: Option<String>| {
        let old = match &o {
            Some(o) => docs.borrow_mut().insert(key.clone(), Doc::Ready(o.clone())),
            None => docs.borrow_mut().remove(&key),
        };
        let Some(Doc::Wait(l)) = old else { return };
        for (id, code) in l {
            match &o {
                Some(o) => run_on_page(&w, &key.0, ctx, id, o, &code),
                None => script_done(&w, &key.0, ctx, id, Some("skrip gagal dijalankan")),
            }
        }
    };
    let w = web.clone();
    devtools(web, &session, "Runtime.evaluate", json!({ "expression": "document", "contextId": ctx }), move |r| {
        let Some(o) = r.and_then(|r| r["result"]["objectId"].as_str().map(String::from)) else { return found(None) };
        let (w2, s2) = (w.clone(), s.clone());
        devtools(&w, &s, "DOM.describeNode", json!({ "objectId": o }), move |r| {
            let Some(n) = r.and_then(|r| r["node"]["backendNodeId"].as_i64()) else { return found(None) };
            devtools(&w2, &s2, "DOM.resolveNode", json!({ "backendNodeId": n }), move |r| {
                found(r.and_then(|r| r["object"]["objectId"].as_str().map(String::from)));
            });
        });
    });
}

fn run_on_page(web: &ICoreWebView2, session: &str, ctx: i64, id: i64, document: &str, code: &str) {
    let args = serde_json::json!({ "objectId": document, "functionDeclaration": code });
    run_in(web, session, ctx, id, "Runtime.callFunctionOn", args);
}

/// Run a script and report that it is done. Commands of one session run in the order they are sent, so the report does
/// not wait for the script's answer.
fn run_in(web: &ICoreWebView2, session: &str, ctx: i64, id: i64, method: &str, args: serde_json::Value) {
    let (w, s) = (web.clone(), session.to_string());
    devtools(web, session, method, args, move |r| {
        let e = r.map(|mut r| r["exceptionDetails"].take()).unwrap_or_default();
        if let Some(e) = e["exception"]["description"].as_str().or(e["text"].as_str()) {
            let js = format!("console.error('HYUN:',{})", serde_json::json!(e));
            devtools(&w, &s, "Runtime.evaluate", serde_json::json!({ "expression": js, "contextId": ctx }), |_| ());
        }
    });
    script_done(web, session, ctx, id, None);
}

fn script_done(web: &ICoreWebView2, session: &str, ctx: i64, id: i64, bad: Option<&str>) {
    let js = format!("__madifySkrip.done({id},{})", serde_json::json!(bad));
    devtools(web, session, "Runtime.evaluate", serde_json::json!({ "expression": js, "contextId": ctx }), |_| ());
}

type Shared = std::rc::Rc<std::cell::RefCell<Vec<String>>>;

const LISTEN_JS: &str = include_str!("../assets/youtube-listen.js");

pub fn youtube_watch(url: &str) -> bool {
    let Some((host, rest)) = url.strip_prefix("https://").and_then(|s| s.split_once('/')) else {
        return false;
    };
    matches!(host, "www.youtube.com" | "youtube.com" | "m.youtube.com")
        && rest.split(['?', '#']).next() == Some("watch")
}

pub fn listen_available(url: &str) -> bool {
    youtube_watch(url) && url.split('#').next().and_then(|u| u.split_once('?'))
        .is_some_and(|(_, query)| query.split('&').any(|pair| pair.strip_prefix("v=").is_some_and(|v| !v.is_empty())))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listen {
    Fresh, Installing, Off, Checking, Audio, Video(u16), Failed,
}

impl Listen {
    fn parse(msg: &str) -> Option<Self> {
        let json: serde_json::Value = serde_json::from_str(msg).ok()?;
        let value = json.get("__hyunListen")?;
        Some(match value.as_str() {
            Some("off") => Self::Off,
            Some("checking") => Self::Checking,
            Some("audio") => Self::Audio,
            Some("video") => Self::Video(0),
            Some("failed") => Self::Failed,
            _ => Self::Video(u16::try_from(value.as_u64()?).ok()?),
        })
    }

    pub fn enabled(self) -> bool {
        matches!(self, Self::Checking | Self::Audio | Self::Video(_))
    }
}

#[test]
fn listen_only_on_watch_pages() {
    assert!(listen_available("https://www.youtube.com/watch?list=a&v=test"));
    assert!(listen_available("https://m.youtube.com/watch?v=test"));
    for url in ["https://youtube.com/watch#?v=test", "https://youtube.com/watch?v=",
        "https://youtube.com.example.org/watch?v=x", "http://youtube.com/watch?v=x",
        "https://www.youtube.com/shorts/test"] {
        assert!(!listen_available(url));
    }
}

#[test]
fn listen_status_is_data_only() {
    assert_eq!(Listen::parse(r#"{"__hyunListen":144}"#), Some(Listen::Video(144)));
    assert_eq!(Listen::parse(r#"{"__hyunListen":"audio"}"#), Some(Listen::Audio));
    for msg in [r#"{"__hyunListen":"enable"}"#, r#"{"__hyunListen":65536}"#, "null"] {
        assert_eq!(Listen::parse(msg), None);
    }
}

/// Parse the 4-bit boolean tab-protection mask sent by `PROTECT_JS`.
/// Never accepts strings, text, or arbitrary payloads.
pub fn protect_mask(msg: &str) -> Option<u8> {
    if msg.len() >= 40 || !msg.contains("\"__hyunProtect\"") {
        return None;
    }
    let json: serde_json::Value = serde_json::from_str(msg).ok()?;
    let n = json.get("__hyunProtect")?.as_u64()?;
    (n <= 15).then_some(n as u8)
}

#[test]
fn protect_mask_is_strictly_4bit_boolean_data() {
    assert_eq!(protect_mask(r#"{"__hyunProtect":0}"#), Some(0));
    assert_eq!(protect_mask(r#"{"__hyunProtect":15}"#), Some(15));
    for bad in [
        r#"{"__hyunProtect":16}"#,
        r#"{"__hyunProtect":"secret"}"#,
        r#"{"__hyunProtect":-1}"#,
        "null",
    ] {
        assert_eq!(protect_mask(bad), None);
    }
}

pub struct View {
    pub listen: Listen,
    ctl: ICoreWebView2Controller,
    web: ICoreWebView2,
    pub suspended: bool,
    pub suspending: bool,
    low_memory: bool,
    // Hidden controllers retain their size. Skip redundant COM calls on tab switches.
    bounds: Cell<Option<RECT>>,
    /// Names of the extensions whose user scripts can already run in this tab.
    armed: Shared,
    /// Notifications of the site's workers are taken over; see `hear_workers`.
    workers: Cell<bool>,
    /// DevTools sessions of frames from other sites, which live in their own process.
    frames: Shared,
    /// Number of the installed quick translation script, so that it can be removed.
    quick: Slot,
    /// The same, for the script that holds back autoplay.
    still: Slot,
    shield: Slot,
    /// Installed Work Mini Mode script id, removed cleanly on exit.
    mini: Slot,
    /// Site whose pages are dark on their own, so they are not darkened again. Empty: none.
    unlit: Slot,
    /// The next navigation was asked for by Madify itself: the address box, a bookmark, a new tab.
    ours: std::rc::Rc<Cell<bool>>,
}

type Slot = std::rc::Rc<std::cell::RefCell<String>>;

fn darken(web: &ICoreWebView2, on: bool) {
    let args = if on { serde_json::json!({ "enabled": true }) } else { serde_json::json!({}) };
    devtools(web, "", "Emulation.setAutoDarkModeOverride", args, |_| ());
}

/// The engine does not tell what the ad blocker package stopped, so the requests of a loaded page are counted afterwards.
/// Private windows are left out: their blocked requests are counted one by one.
fn tally(web: &ICoreWebView2) {
    let private = web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() }).is_ok_and(|p| flag(|b| unsafe { p.IsInPrivateModeEnabled(b) }));
    if !ADBLOCK.get() || private {
        return;
    }
    let page = read(|p| unsafe { web.Source(p) });
    if !crate::shield::full(&page) { return; }
    let js = "performance.getEntriesByType('resource').map(e=>e.name.split('/')[2]||'').filter(h=>h&&h!==location.host).join(' ')";
    let ask = serde_json::json!({ "expression": js, "returnByValue": true });
    devtools(web, "", "Runtime.evaluate", ask, move |r| {
        let Some(hosts) = r.and_then(|r| r["result"]["value"].as_str().map(str::to_string)) else { return };
        let hosts: Vec<&str> = hosts.split(' ').filter(|h| !h.is_empty()).collect();
        if !hosts.is_empty() {
            BLOCK_COUNT.set(BLOCK_COUNT.get() + crate::blocker::count_ads(&hosts, &page));
        }
    });
}

/// Leave a page alone when it is dark on its own: the engine would turn its dark gradients white.
fn judge(web: &ICoreWebView2, unlit: &Slot) {
    if !NIGHT.get() {
        return;
    }
    let host = host_of(&read(|p| unsafe { web.Source(p) })).to_string();
    if host.is_empty() {
        return;
    }
    let (w, unlit) = (web.clone(), unlit.clone());
    let ask = serde_json::json!({ "expression": DARK_JS, "returnByValue": true });
    devtools(web, "", "Runtime.evaluate", ask, move |r| {
        // No answer, or another site has opened in the meantime: change nothing.
        let Some(dark) = r.and_then(|r| r["result"]["value"].as_bool()) else { return };
        if host_of(&read(|p| unsafe { w.Source(p) })) != host {
            return;
        }
        let now = if dark { host } else { String::new() };
        let was = unlit.replace(now);
        if was.is_empty() == dark {
            darken(&w, NIGHT.get() && !dark);
        }
    });
}

impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            let _ = self.ctl.Close();
        }
    }
}

impl View {
    // Register only on demand and wait for registration before reloading this view.
    pub fn toggle_listen(&mut self, id: u64) {
        if self.listen == Listen::Installing || !listen_available(&self.source()) { return; }
        if self.listen == Listen::Fresh {
            let done = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |_, token| {
                post(Ev::ListenReady(id, !token.is_empty()));
                Ok(())
            }));
            let js = HSTRING::from(format!("{LISTEN_JS}()"));
            self.listen = Listen::Installing;
            if unsafe { self.web.AddScriptToExecuteOnDocumentCreated(&js, &done) }.is_err() {
                post(Ev::ListenReady(id, false));
            }
            return;
        }
        let enable = !self.listen.enabled();
        let js = HSTRING::from(format!("{LISTEN_JS}({enable})"));
        let done = ExecuteScriptCompletedHandler::create(Box::new(move |_, _| Ok(())));
        self.listen = if unsafe { self.web.ExecuteScript(&js, &done) }.is_err() {
            Listen::Failed
        } else if enable { Listen::Checking } else { Listen::Off };
    }

    pub fn new(ctl: ICoreWebView2Controller, env: &Env, id: u64) -> Res<Self> {
        Self::new_with_shield(ctl, env, id, None)
    }

    pub fn new_with_shield(ctl: ICoreWebView2Controller, env: &Env, id: u64, shield_dir: Option<&Path>) -> Res<Self> {
        let web = unsafe { ctl.CoreWebView2()? };
        let v = Self { ctl, web, listen: Listen::Fresh, suspended: false, suspending: false, low_memory: false, bounds: Cell::new(None), armed: Default::default(), workers: Default::default(), frames: Default::default(), quick: Default::default(), still: Default::default(), shield: Default::default(), mini: Default::default(), unlit: Default::default(), ours: Default::default() };
        // Cold-profile zero-gap dual-layer shield:
        // Arm the full in-memory Rust EasyList/EasyPrivacy domain filter (`hosts.txt`) immediately
        // before hooking `WebResourceRequested` so request #1 of page #1 is 100% protected while
        // WebView2 compiles the 13,176-rule DNR extension asynchronously in parallel (~200ms faster FCP).
        if let Some(dir) = shield_dir {
            DNR_FALLBACK.set(true);
            v.refresh_shield(dir, Some(id));
        }
        v.hook(env, id)?;
        let _ = v.identity();
        if id != POP_ID && TR_CFG.with(|c| c.borrow().1) {
            v.quick_script();
        }
        v.scheme();
        if id != POP_ID && NIGHT.get() {
            v.night();
        }
        v.paper(LOOK.get().1);
        if id != POP_ID && MINI_MODE.get() {
            v.sync_mini_mode(true);
        }
        Ok(v)
    }

    fn hook(&self, env: &Env, id: u64) -> Res<()> {
        let (web, ctl) = (&self.web, &self.ctl);
        let mut t = 0i64;
        let t = &mut t;
        unsafe {
            web.add_DocumentTitleChanged(
                &DocumentTitleChangedEventHandler::create(Box::new(move |w, _| {
                    if let Some(w) = w {
                        post(Ev::Title(id, read(|p| w.DocumentTitle(p))));
                    }
                    Ok(())
                })),
                t,
            )?;
            web.add_SourceChanged(
                &SourceChangedEventHandler::create(Box::new(move |w, a| {
                    if let (Some(w), Some(a)) = (w, a) {
                        post(Ev::Source(id, read(|p| w.Source(p)), flag(|p| a.IsNewDocument(p))));
                    }
                    Ok(())
                })),
                t,
            )?;
            let (ours, trusted, shady) = (self.ours.clone(), Cell::new(false), std::rc::Rc::new(Cell::new(false)));
            // Scripts of an ad network that takes over tabs were found on this page.
            let (found, clean) = (shady.clone(), shady.clone());
            web.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |w, a| {
                    let (Some(w), Some(a)) = (w, a) else { return Ok(()) };
                    if !flag(|p| a.IsRedirected(p)) {
                        let mut kind = COREWEBVIEW2_NAVIGATION_KIND_NEW_DOCUMENT;
                        if let Ok(a) = a.cast::<ICoreWebView2NavigationStartingEventArgs3>() {
                            let _ = a.NavigationKind(&mut kind);
                        }
                        trusted.set(ours.replace(false) || kind != COREWEBVIEW2_NAVIGATION_KIND_NEW_DOCUMENT);
                    }
                    // A page that sends the tab to an ad: the tab stays where it is.
                    if ADBLOCK.get() && !trusted.get() && id != POP_ID {
                        let (to, from, asked) = (read(|p| a.Uri(p)), read(|p| w.Source(p)), flag(|p| a.IsUserInitiated(p)));
                        let away = crate::blocker::base(host_of(&to)) != crate::blocker::base(host_of(&from));
                        if crate::shield::mode(&from) != crate::shield::Mode::Off &&
                            ((!asked && ((shady.get() && away && from.starts_with("http")) || crate::blocker::bet_popup(&to, &from)))
                            || crate::blocker::is_ad_page(&to, &from, asked)) {
                            BLOCK_COUNT.set(BLOCK_COUNT.get() + 1);
                            return a.SetCancel(true);
                        }
                    }
                    post(Ev::Loading(id));
                    Ok(())
                })),
                t,
            )?;
            let unlit = self.unlit.clone();
            web.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |w, a| {
                    let mut code = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                    let ok = a.is_some_and(|a| {
                        let _ = a.WebErrorStatus(&mut code);
                        flag(|p| a.IsSuccess(p))
                    });
                    post(Ev::Loaded(id, ok, code.0));
                    if let (Some(w), true) = (w, ok && id != POP_ID) {
                        tally(&w);
                        judge(&w, &unlit);
                    }
                    Ok(())
                })),
                t,
            )?;
            web.add_PermissionRequested(
                &PermissionRequestedEventHandler::create(Box::new(move |_, a| {
                    let Some(a) = a else { return Ok(()) };
                    let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                    a.PermissionKind(&mut kind)?;
                    if kind != COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS {
                        return Ok(()); // the engine asks for the others by itself
                    }
                    a.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
                    // Only an answer of the user is remembered, not a refusal without a question.
                    if let Ok(a3) = a.cast::<ICoreWebView2PermissionRequestedEventArgs3>() {
                        a3.SetSavesInProfile(false)?;
                    }
                    if id != POP_ID {
                        let ask = NoteAsk { hold: a.GetDeferral()?, args: a.clone() };
                        post(Ev::NoteAsk(id, ask, read(|p| a.Uri(p)).into(), flag(|p| a.IsUserInitiated(p))));
                    }
                    Ok(())
                })),
                t,
            )?;
            if let Ok(w24) = web.cast::<ICoreWebView2_24>() {
                w24.add_NotificationReceived(
                    &NotificationReceivedEventHandler::create(Box::new(move |_, a| {
                        let Some(a) = a else { return Ok(()) };
                        let n = a.Notification()?;
                        a.SetHandled(true)?;
                        n.add_CloseRequested(
                            &NotificationCloseRequestedEventHandler::create(Box::new(|n, _| {
                                if let Some(n) = n {
                                    crate::note::withdraw(&n);
                                }
                                Ok(())
                            })),
                            &mut 0,
                        )?;
                        let text = |f: &dyn Fn(*mut PWSTR) -> windows::core::Result<()>| String::from(read(f));
                        let m = crate::note::Message {
                            origin: crate::note::origin(&text(&|p| a.SenderOrigin(p))).unwrap_or_default().into(),
                            title: text(&|p| n.Title(p)),
                            body: text(&|p| n.Body(p)),
                            tag: text(&|p| n.Tag(p)),
                            silent: flag(|p| n.IsSilent(p)),
                            from: crate::note::From::Page(id, n),
                        };
                        post(Ev::Note(m));
                        Ok(())
                    })),
                    t,
                )?;
            }
            let unlit = self.unlit.clone();
            web.add_ContentLoading(
                &ContentLoadingEventHandler::create(Box::new(move |w, _| {
                    clean.set(false);
                    let Some(w) = w else { return Ok(()) };
                    let url = read(|p| w.Source(p));
                    if id != POP_ID && crate::shield::full(&url) {
                        if let Some(js) = crate::blocker::hide_script(&url) {
                            let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
                            let _ = w.ExecuteScript(&HSTRING::from(js), &done);
                        }
                    }
                    // Pages of the same site keep the verdict, so that they do not flash.
                    if !unlit.borrow().is_empty() && host_of(&read(|p| w.Source(p))) != *unlit.borrow() {
                        unlit.borrow_mut().clear();
                        darken(&w, NIGHT.get());
                    }
                    Ok(())
                })),
                t,
            )?;
            web.add_HistoryChanged(
                &HistoryChangedEventHandler::create(Box::new(move |w, _| {
                    if let Some(w) = w {
                        post(Ev::Nav(id, flag(|p| w.CanGoBack(p)), flag(|p| w.CanGoForward(p))));
                    }
                    Ok(())
                })),
                t,
            )?;
            web.add_WindowCloseRequested(
                &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                    post(Ev::CloseTab(id));
                    Ok(())
                })),
                t,
            )?;
            web.add_ContainsFullScreenElementChanged(
                &ContainsFullScreenElementChangedEventHandler::create(Box::new(move |w, _| {
                    if let Some(w) = w {
                        post(Ev::PageFullscreen(id, flag(|p| w.ContainsFullScreenElement(p))));
                    }
                    Ok(())
                })),
                t,
            )?;
            // When the user last pressed the mouse in a way that opens links in the background; see `BEHIND_JS`.
            let behind: std::rc::Rc<std::cell::Cell<Option<std::time::Instant>>> = Default::default();
            let pressed = behind.clone();
            // When Ctrl+S was last pressed on this page. A message from the page alone does not open the dialog.
            let saving: std::rc::Rc<std::cell::Cell<Option<std::time::Instant>>> = Default::default();
            // Burst limiter for forced cross-site new-tab spam (event-driven, zero polling).
            let last_popup: std::rc::Rc<std::cell::Cell<Option<std::time::Instant>>> = Default::default();
            web.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |w, a| {
                    let Some(a) = a else { return Ok(()) };
                    if !flag(|p| a.IsUserInitiated(p)) {
                        return a.SetHandled(true); // pop-up without a click: block
                    }
                    let has_size = a.WindowFeatures().is_ok_and(|f| flag(|p| f.HasSize(p)));
                    let back = id != POP_ID && behind.get().is_some_and(|t| t.elapsed().as_secs() < 5);
                    if let (Some(w), true) = (w, ADBLOCK.get()) {
                        let (to, from) = (read(|p| a.Uri(p)), read(|p| w.Source(p)));
                        if crate::shield::mode(&from) != crate::shield::Mode::Off {
                            if crate::blocker::should_block_new_window(&to, &from, has_size) {
                                BLOCK_COUNT.set(BLOCK_COUNT.get() + 1);
                                return a.SetHandled(true);
                            }
                            let cross_site = !from.is_empty()
                                && !to.is_empty()
                                && crate::store::host_of(&to).to_ascii_lowercase() != crate::store::host_of(&from).to_ascii_lowercase();
                            if cross_site && !has_size && !back {
                                let now = std::time::Instant::now();
                                if last_popup.get().is_some_and(|t| now.duration_since(t).as_millis() < 800) {
                                    BLOCK_COUNT.set(BLOCK_COUNT.get() + 1);
                                    return a.SetHandled(true);
                                }
                                last_popup.set(Some(now));
                            }
                        }
                    }
                    // Windows with a specific size (such as Google sign-in) need window.opener, so let WebView2
                    // open them as real windows.
                    if has_size {
                        return Ok(());
                    }
                    a.SetHandled(true)?;
                    let u = read(|p| a.Uri(p));
                    post(if back { Ev::OpenBack(id, u.into()) } else { Ev::OpenTab(id, u) });
                    Ok(())
                })),
                t,
            )?;
            if let (Ok(w11), true) = (web.cast::<ICoreWebView2_11>(), id != POP_ID) {
                w11.add_ContextMenuRequested(
                    &ContextMenuRequestedEventHandler::create(Box::new(move |_, a| {
                        let Some(a) = a else { return Ok(()) };
                        let (on, items) = (a.ContextMenuTarget()?, page_items(&a.MenuItems()?)?);
                        let text: String = if flag(|p| on.HasSelection(p)) { read(|p| on.SelectionText(p)).into() } else { String::new() };
                        let link: String = if flag(|p| on.HasLinkUri(p)) { read(|p| on.LinkUri(p)).into() } else { String::new() };
                        let mut at = windows::Win32::Foundation::POINT::default();
                        a.Location(&mut at)?;
                        // Madify draws the menu itself; the engine waits for the answer.
                        let ask = std::rc::Rc::new(PageAsk { hold: a.GetDeferral()?, args: a.clone() });
                        a.SetHandled(true)?;
                        post(Ev::PageMenu(id, PageMenu { ask, items, at, link, text: text.split_whitespace().collect::<Vec<_>>().join(" ") }));
                        Ok(())
                    })),
                    t,
                )?;
            }
            web.add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |_, a| {
                    let mut k = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                    if let Some(a) = a {
                        a.ProcessFailedKind(&mut k)?;
                        if k == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
                            post(Ev::EngineDied);
                        }
                    }
                    Ok(())
                })),
                t,
            )?;
            if let Ok(w2) = web.cast::<ICoreWebView2_2>() {
                let (first, unlit) = (Cell::new(true), self.unlit.clone());
                w2.add_DOMContentLoaded(
                    &DOMContentLoadedEventHandler::create(Box::new(move |w, _| {
                        if id != POP_ID && ADBLOCK.get() {
                            post(Ev::ApplyElements(id));
                        }
                        if first.replace(false) {
                            post(Ev::Dom(id));
                        }
                        if let (Some(w), true) = (w, id != POP_ID) {
                            judge(&w, &unlit);
                        }
                        Ok(())
                    })),
                    t,
                )?;
            }
            if let Ok(w4) = web.cast::<ICoreWebView2_4>() {
                w4.add_DownloadStarting(
                    &DownloadStartingEventHandler::create(Box::new(move |_, a| {
                        let Some(a) = a else { return Ok(()) };
                        let op = a.DownloadOperation()?;
                        // Extension packages (.crx) are not downloaded as files (which often fails): they are
                        // installed directly.
                        let path: String = read(|p| a.ResultFilePath(p)).into();
                        if let Some(cid) = crate::crx::download_id(&dl_url(&op), &path) {
                            a.SetCancel(true)?;
                            post(Ev::InstallCrx(cid));
                            return Ok(());
                        }
                        a.SetHandled(true)?; // the built-in panel is replaced by the Downloads page
                        if ASK.get() {
                            let hold = a.GetDeferral()?;
                            post(Ev::DlAsk(DlAsk { tab: id, args: a, hold, op, path: path.into() }));
                            return Ok(());
                        }
                        dl_begin(id, &op)
                    })),
                    t,
                )?;
            }
            if let Ok(w8) = web.cast::<ICoreWebView2_8>() {
                w8.add_IsDocumentPlayingAudioChanged(
                    &IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |w, _| {
                        if let Some(w) = w.and_then(|w| w.cast::<ICoreWebView2_8>().ok()) {
                            post(Ev::Audio(id, flag(|p| w.IsDocumentPlayingAudio(p))));
                        }
                        Ok(())
                    })),
                    t,
                )?;
            }
            if let Ok(w15) = web.cast::<ICoreWebView2_15>() {
                w15.add_FaviconChanged(
                    &FaviconChangedEventHandler::create(Box::new(move |w, _| {
                        let Some(w) = w.and_then(|w| w.cast::<ICoreWebView2_15>().ok()) else { return Ok(()) };
                        w.GetFavicon(
                            COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG,
                            &GetFaviconCompletedHandler::create(Box::new(move |_, s| {
                                let (img, bytes) = match s {
                                    Some(s) => (Image::from_stream(&s), stream_bytes(&s)),
                                    None => (None, Vec::new()),
                                };
                                post(Ev::Favicon(id, img, bytes));
                                Ok(())
                            })),
                        )
                    })),
                    t,
                )?;
            }
            // Per-domain filters are matched in the engine process, so ordinary requests are not slowed down.
            for d in BLOCKED {
                for p in [format!("*://{d}/*"), format!("*://*.{d}/*")] {
                    web.AddWebResourceRequestedFilter(&HSTRING::from(p), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
                }
            }
            // Frames from other sites are only covered by the newer kind of filter.
            let web22 = web.cast::<ICoreWebView2_22>();
            let watch = |pattern: PCWSTR, what| match &web22 {
                Ok(w) => w.AddWebResourceRequestedFilterWithRequestSourceKinds(pattern, what, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL),
                Err(_) => web.AddWebResourceRequestedFilter(pattern, what),
            };
            watch(windows::core::w!("https://madify.invalid/*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
            // Include cross-origin player frames without inspecting every fetch or XHR.
            for host in crate::store::FRAME_AD_HOSTS {
                for pattern in [format!("*://{host}/*"), format!("*://*.{host}/*")] {
                    watch(PCWSTR(HSTRING::from(pattern).as_ptr()), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
                }
            }
            for p in AD_SCRIPTS {
                watch(PCWSTR(HSTRING::from(p.replace('#', &"?".repeat(32))).as_ptr()), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT)?;
            }
            if id != POP_ID {
                // For the media menu: what `<video>` and `<audio>` load, and playlists loaded by scripts.
                watch(windows::core::w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA)?;
                watch(windows::core::w!("*.m3u8*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
            }
            let private = web.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()).is_ok_and(|p| flag(|b| p.IsInPrivateModeEnabled(b)));
            if private || DNR_FALLBACK.get() {
                // In private mode (or when DNR fails), requests are checked against the full in-memory domain list.
                for what in [
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING,
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER,
                ] {
                    watch(windows::core::w!("*"), what)?;
                }
            }
            let env = env.clone();
            let (names, frames) = (self.armed.clone(), self.frames.clone());
            web.add_WebResourceRequested(
                &WebResourceRequestedEventHandler::create(Box::new(move |w, a| {
                    let Some(a) = a else { return Ok(()) };
                    let mut ctx = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
                    a.ResourceContext(&mut ctx)?;
                    let req = a.Request()?;
                    let url = read(|p| req.Uri(p));
                    let names = names.borrow();
                    // `assets/skrip.js` has just started in a frame and needs its functions.
                    if !names.is_empty() && url == READY {
                        let r = env.CreateWebResourceResponse(None, 204, windows::core::w!("OK"), &HSTRING::from("Cache-Control: no-store"))?;
                        a.SetResponse(&r)?;
                        if let Some(w) = w {
                            frames.borrow().iter().for_each(|s| bind_scripts(&w, s, &names));
                            // The answer arrives once the function is there, so the script does not have to wait for a timer.
                            let hold = a.GetDeferral()?;
                            bind_scripts(&w, "", &names);
                            devtools(&w, "", "Runtime.evaluate", serde_json::json!({ "expression": "0" }), move |_| {
                                let _ = hold.Complete();
                            });
                        }
                        return Ok(());
                    }
                    let page = std::cell::LazyCell::new(|| w.as_ref().map(|w| read(|p| w.Source(p))).unwrap_or_default());
                    let script = ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT;
                    let filter = ADBLOCK.get() && ctx != COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT && crate::shield::full(&page);
                    let ad_script = filter && script && is_ad_script(&url, &page);
                    if !filter && script && crate::shield::mode(&page) == crate::shield::Mode::Popups && is_ad_script(&url, &page) {
                        found.set(true);
                    }
                    if filter && (ad_script || is_blocked(&url) || (private || DNR_FALLBACK.get()) && crate::blocker::is_ad_request(&url, &page)) {
                        let r = env.CreateWebResourceResponse(
                            None,
                            403,
                            &HSTRING::from("Blocked"),
                            &HSTRING::new(),
                        )?;
                        a.SetResponse(&r)?;
                        if ad_script {
                            found.set(true);
                        }
                        BLOCK_COUNT.set(BLOCK_COUNT.get() + 1);
                        return Ok(());
                    }
                    let media = ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA;
                    if id != POP_ID && (media || url.contains(".m3u8")) {
                        let heads = req.Headers()?;
                        let head = |name| read(|p| heads.GetHeader(name, p));
                        let mut from = head(windows::core::w!("Referer"));
                        if from.is_empty() {
                            from = (*page).clone();
                        }
                        let (origin, ua) = (head(windows::core::w!("Origin")), head(windows::core::w!("User-Agent")));
                        if let Some(m) = crate::media::classify_request(&url, media, &from, &origin, &ua) {
                            post(Ev::MediaFound(id, m));
                        }
                    }
                    Ok(())
                })),
                t,
            )?;
            if id != POP_ID {
                // Links & protection state inside each child iframe: tracked independently by a
                // unique Rust-assigned frame ID and automatically cleared on frame navigation or destruction.
                if let Ok(w4) = web.cast::<ICoreWebView2_4>() {
                    static NEXT_FID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                    let (pressed, saving) = (pressed.clone(), saving.clone());
                    w4.add_FrameCreated(
                        &FrameCreatedEventHandler::create(Box::new(move |_, a| {
                            let Some(a) = a else { return Ok(()) };
                            let frame = a.Frame()?;
                            let fid = NEXT_FID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let _ = frame.add_Destroyed(
                                &FrameDestroyedEventHandler::create(Box::new(move |_, _| {
                                    post(Ev::Protect(id, 0, Some(fid)));
                                    Ok(())
                                })),
                                &mut 0,
                            );
                            let (f, pressed) = (frame.cast::<ICoreWebView2Frame2>()?, pressed.clone());
                            let _ = f.add_NavigationStarting(
                                &FrameNavigationStartingEventHandler::create(Box::new(move |_, _| {
                                    post(Ev::Protect(id, 0, Some(fid)));
                                    Ok(())
                                })),
                                &mut 0,
                            );
                            let saving = saving.clone();
                            f.add_WebMessageReceived(
                                &FrameWebMessageReceivedEventHandler::create(Box::new(move |_, a| {
                                    let msg = a.map(|a| read(|p| a.WebMessageAsJson(p))).unwrap_or_default();
                                    if msg.len() < 40 && msg.contains("\"__madify_back\"") {
                                        pressed.set(msg.contains('1').then(std::time::Instant::now));
                                    } else if let Some(mask) = protect_mask(&msg) {
                                        post(Ev::Protect(id, mask, Some(fid)));
                                    }
                                    save_asked(&msg, &saving);
                                    Ok(())
                                })),
                                &mut 0,
                            )
                        })),
                        t,
                    )?;
                }
                let saving = saving.clone();
                web.add_WebMessageReceived(
                    &WebMessageReceivedEventHandler::create(Box::new(move |w, a| {
                        let Some(a) = a else { return Ok(()) };
                        let msg = read(|p| a.WebMessageAsJson(p));
                        if msg.len() < 72 && msg.contains("\"__hyunListen\"") {
                            let at = read(|p| a.Source(p));
                            if listen_available(&at) && w.is_some_and(|w| read(|p| w.Source(p)) == at) {
                                if let Some(state) = Listen::parse(&msg) {
                                    post(Ev::ListenStatus(id, state));
                                }
                            }
                        } else if msg.contains("\"__madify_add\"") {
                            // The id comes from the tab's address, not from the message: only store pages are
                            // listened to.
                            let at = w.map(|w| read(|p| w.Source(p))).unwrap_or_default();
                            if let Some(ext) = crate::crx::store_id(&at) {
                                post(Ev::InstallCrx(ext.into()));
                            }
                        } else if msg.len() < 1_000_000 && msg.contains("\"__madify_tr\"") {
                            post(Ev::TrReq(id, msg));
                        } else if let Some(mask) = protect_mask(&msg) {
                            post(Ev::Protect(id, mask, None));
                        } else if msg.len() < 40 && msg.contains("\"__madify_back\"") {
                            pressed.set(msg.contains('1').then(std::time::Instant::now));
                        } else {
                            save_asked(&msg, &saving);
                        }
                        Ok(())
                    })),
                    t,
                )?;
            }
            // Ctrl+wheel and pinching on the page; also fires when the engine changes the zoom after a navigation.
            ctl.add_ZoomFactorChanged(
                &ZoomFactorChangedEventHandler::create(Box::new(move |_, _| {
                    post(Ev::Zoomed(id));
                    Ok(())
                })),
                t,
            )?;
            ctl.add_AcceleratorKeyPressed(
                &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, a| {
                    let Some(a) = a else { return Ok(()) };
                    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                    a.KeyEventKind(&mut kind)?;
                    if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                        && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
                    {
                        return Ok(());
                    }
                    let mut vk = 0;
                    a.VirtualKey(&mut vk)?;
                    let chord = keys::held(vk as u16);
                    if keys::given_up(chord) {
                        // The page may use it now, but the engine would still do the old thing (reload with F5).
                        if let Ok(a) = a.cast::<ICoreWebView2AcceleratorKeyPressedEventArgs2>() {
                            a.SetIsBrowserAcceleratorKeyEnabled(false)?;
                        }
                        return Ok(());
                    }
                    if let Some(cmd) = key_to_cmd(vk as u16) {
                        if cmd == Cmd::SavePage && chord == keys::CTRL | windows::Win32::UI::Input::KeyboardAndMouse::VK_S.0 as u32 {
                            // Editors on the web save with it too, so the page goes first; see `KEYS_JS`.
                            saving.set(Some(std::time::Instant::now()));
                            return Ok(());
                        }
                        a.SetHandled(true)?;
                        post(Ev::Cmd(cmd));
                    }
                    Ok(())
                })),
                t,
            )?;
        }
        Ok(())
    }

    /// Madify introduces itself as Madify, not Edge: the Edg/ token is removed from the user agent and the brand
    /// list (Sec-CH-UA, navigator.userAgentData) is replaced.
    fn identity(&self) -> Res<()> {
        unsafe {
            let set: ICoreWebView2Settings2 = self.web.Settings()?.cast()?;
            set.SetIsBuiltInErrorPageEnabled(false)?; // replaced by HYUN's error page
            // WebView2's built-in password manager: offer to save credentials and fill them in. Its storage is
            // encrypted by the web engine (DPAPI) in the profile; private windows still store nothing. if-let
            // keeps this safe on old WebView2 runtimes.
            if let Ok(s4) = self.web.Settings()?.cast::<ICoreWebView2Settings4>() {
                let _ = s4.SetIsPasswordAutosaveEnabled(true);
                let _ = s4.SetIsGeneralAutofillEnabled(true);
            }
            let ua = read(|p| set.UserAgent(p));
            let ua: Vec<&str> = ua.split(' ').filter(|w| !w.starts_with("Edg")).collect();
            let ua = ua.join(" ");
            set.SetUserAgent(&HSTRING::from(&ua))?;
            let full = version();
            let full = full.split(' ').next().unwrap_or("").to_string();
            let major = full.split('.').next().unwrap_or("");
            // "Google Chrome" is included so that sites (the Chrome Web Store among them) recognize Madify as an
            // ordinary Chromium browser, not as Edge or an unknown browser; "Madify" stays as its real identity.
            let list = |engine: &str, own: &str, other: &str| {
                serde_json::json!([
                    { "brand": "Chromium", "version": engine },
                    { "brand": "Google Chrome", "version": engine },
                    { "brand": "HYUN", "version": own },
                    { "brand": "Not_A Brand", "version": other },
                ])
            };
            let me = env!("CARGO_PKG_VERSION");
            // Combine unconditional document-created scripts into a single COM registration
            // to eliminate 4 extra IPC round-trips on every new tab and startup.
            let fix = BRANDS_JS.replace("$FULL", me).replace("$MAJOR", me.split('.').next().unwrap_or("1"));
            let mut boot = String::with_capacity(fix.len() + STOREFIX.len() + BEHIND_JS.len() + KEYS_JS.len() + PROTECT_JS.len() + NOTE_JS.len() + 16);
            boot.push_str(&fix);
            boot.push(';');
            boot.push_str(STOREFIX);
            boot.push(';');
            boot.push_str(BEHIND_JS);
            boot.push(';');
            boot.push_str(KEYS_JS);
            boot.push(';');
            boot.push_str(PROTECT_JS);
            if self.web.cast::<ICoreWebView2_24>().is_ok() {
                boot.push(';');
                boot.push_str(NOTE_JS);
            }
            let done = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
            self.web.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(boot), &done)?;
            // Ad cleanup for YouTube and Spotify, part of the ad blocker.
            self.shield_script();
            let meta = serde_json::json!({
                "userAgent": ua,
                "userAgentMetadata": {
                    "brands": list(major, me.split('.').next().unwrap_or("1"), "99"),
                    "fullVersionList": list(&full, me, "99.0.0.0"),
                    "platform": "Windows",
                    "platformVersion": platform_version(),
                    "architecture": if cfg!(target_arch = "aarch64") { "arm" } else { "x86" },
                    "bitness": "64",
                    "model": "",
                    "mobile": false,
                },
            });
            self.web.CallDevToolsProtocolMethod(windows::core::w!("Emulation.setUserAgentOverride"), &HSTRING::from(meta.to_string()), None)
        }
    }
    /// Sites that support dark mode follow Madify's theme.
    pub fn post_msg(&self, json: &str) {
        let _ = unsafe { self.web.PostWebMessageAsJson(&HSTRING::from(json)) };
    }
    fn translate_js() -> String {
        TR_CFG.with(|c| crate::translate::init_js(&c.borrow().0, c.borrow().1, LOOK.get().0))
    }
    /// Install the translator on this page if it is not there yet, then translate.
    pub fn translate_page(&self, target: &str) {
        let msg = serde_json::json!({ "__madify_tr": true, "cmd": "translate", "tl": crate::translate::valid_target(target) }).to_string();
        let web = self.web.clone();
        let done = ExecuteScriptCompletedHandler::create(Box::new(move |_, _| unsafe { web.PostWebMessageAsJson(&HSTRING::from(&msg)) }));
        let _ = unsafe { self.web.ExecuteScript(&HSTRING::from(Self::translate_js()), &done) };
    }
    /// Translate a piece of text and show the answer near `at`, a point on the page.
    pub fn translate_text(&self, text: &str, at: windows::Win32::Foundation::POINT) {
        let msg = serde_json::json!({ "__madify_tr": true, "cmd": "quick", "text": text, "x": at.x, "y": at.y }).to_string();
        let web = self.web.clone();
        let done = ExecuteScriptCompletedHandler::create(Box::new(move |_, _| unsafe { web.PostWebMessageAsJson(&HSTRING::from(&msg)) }));
        let _ = unsafe { self.web.ExecuteScript(&HSTRING::from(Self::translate_js()), &done) };
    }
    pub fn translate_restore(&self) {
        self.post_msg(r#"{"__madify_tr":true,"cmd":"restore"}"#);
    }
    /// Reinstall the quick translation script for the next pages, or remove it when turned off.
    fn quick_script(&self) {
        self.swap_script(&self.quick, TR_CFG.with(|c| c.borrow().1).then(Self::translate_js), || {});
    }
    pub fn shield_script(&self) {
        let js = ADBLOCK.get().then(|| {
            let sites = crate::shield::current();
            let policies = serde_json::json!(sites);
            format!(r#"(()=>{{
                const roots = location.ancestorOrigins;
                let host = location.hostname;
                if (roots?.length) try {{ host = new URL(roots[roots.length-1]).hostname; }} catch {{}}
                const mode = ({policies})[host];
                if (mode === "off") return;
                {POPUP_GUARD};
                if (mode === "popups") return;
                {ADCLEAN};
                {WALL_JS}
            }})()"#)
        });
        self.swap_script(&self.shield, js, || {});
    }

    /// Arm full in-memory EasyList/EasyPrivacy (`hosts.txt`) filtering on this WebView when DNR is compiling or fails.
    pub fn arm_fallback_filter(&self) {
        DNR_FALLBACK.set(true);
        unsafe {
            let w22 = self.web.cast::<ICoreWebView2_22>().ok();
            for what in [
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER,
            ] {
                if let Some(w) = &w22 {
                    let _ = w.AddWebResourceRequestedFilterWithRequestSourceKinds(
                        windows::core::w!("*"),
                        what,
                        COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
                    );
                } else {
                    let _ = self.web.AddWebResourceRequestedFilter(windows::core::w!("*"), what);
                }
            }
        }
    }

    /// Remove the temporary wildcard fallback filters once WebView2's native DNR extension is active,
    /// eliminating steady-state WebResourceRequested IPC overhead on normal profiles.
    pub fn disarm_fallback_filter(&self) {
        let private = self.web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() })
            .is_ok_and(|p| flag(|b| unsafe { p.IsInPrivateModeEnabled(b) }));
        if private {
            return;
        }
        unsafe {
            let w22 = self.web.cast::<ICoreWebView2_22>().ok();
            for what in [
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER,
            ] {
                if let Some(w) = &w22 {
                    let _ = w.RemoveWebResourceRequestedFilterWithRequestSourceKinds(
                        windows::core::w!("*"),
                        what,
                        COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
                    );
                } else {
                    let _ = self.web.RemoveWebResourceRequestedFilter(windows::core::w!("*"), what);
                }
            }
        }
    }

    pub fn refresh_shield(&self, dir: &Path, first: Option<u64>) {
        let notify = move |ok| post(match first { Some(id) => Ev::ShieldFirst(id, ok), None => Ev::ShieldReady(ok) });
        let start = self.web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() })
            .and_then(|p| p.cast::<ICoreWebView2Profile7>()).and_then(|p| {
                let done = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(move |hr, ext| {
                    notify(hr.is_ok() && ext.is_some());
                    Ok(())
                }));
                unsafe { p.AddBrowserExtension(&HSTRING::from(dir), &done) }
            });
        if start.is_err() { notify(false); }
    }

    /// Hold back or release autoplay, starting with the next page.
    pub fn still_script(&self) {
        self.swap_script(&self.still, STILL.get().then(|| STILL_JS.to_string()), || {});
    }
    /// Apply or remove Work Mini Mode compact CSS for YouTube/TikTok on both the current document
    /// and future navigations in this tab.
    pub fn sync_mini_mode(&self, on: bool) {
        self.swap_script(&self.mini, on.then(|| MINI_CSS_JS.to_string()), || {});
        let js = if on { MINI_CSS_JS } else { MINI_CSS_OFF_JS };
        let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
        let _ = unsafe { self.web.ExecuteScript(&HSTRING::from(js), &done) };
    }
    /// Immediately pause active HTML5 `<video>` / `<audio>` elements when Boss Key hides HYUN.
    pub fn boss_pause(&self) {
        let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
        let _ = unsafe { self.web.ExecuteScript(&HSTRING::from(BOSS_PAUSE_JS), &done) };
    }
    /// Cancel HTML5 fullscreen if a page (e.g. YouTube double-click) tries to enter fullscreen in Work Mini Mode.
    pub fn exit_fullscreen(&self) {
        let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
        let _ = unsafe { self.web.ExecuteScript(windows::core::w!("try{if(document.fullscreenElement)document.exitFullscreen()}catch{}"), &done) };
    }
    /// This tab's first page. When videos are held back, the page waits until the script is registered
    /// (`Ev::First`), because a page opened earlier would not be held.
    pub fn first(&self, id: u64, url: &str) {
        if !STILL.get() || !self.swap_script(&self.still, Some(STILL_JS.to_string()), move || post(Ev::First(id))) {
            self.go(url);
        }
    }
    /// Replace the startup script whose number is recorded in `slot`. `then` is called once the script is
    /// registered; returns false when there was nothing to register.
    fn swap_script(&self, slot: &Slot, js: Option<String>, then: impl Fn() + 'static) -> bool {
        let old = slot.take();
        if !old.is_empty() {
            let _ = unsafe { self.web.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(old)) };
        }
        let Some(js) = js else { return false };
        let slot = slot.clone();
        let done = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |_, id| {
            slot.replace(id);
            then();
            Ok(())
        }));
        unsafe { self.web.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(js), &done) }.is_ok()
    }
    /// The target language, theme, or quick translation changed: apply it to the open page as well.
    pub fn translate_cfg(&self) {
        self.quick_script();
        let (tl, quick) = TR_CFG.with(|c| c.borrow().clone());
        if quick {
            let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
            let _ = unsafe { self.web.ExecuteScript(&HSTRING::from(Self::translate_js()), &done) };
        }
        let msg = serde_json::json!({ "__madify_tr": true, "cmd": "config", "tl": crate::translate::valid_target(&tl), "quick": quick, "dark": LOOK.get().0 });
        self.post_msg(&msg.to_string());
    }
    pub fn scheme(&self) {
        let v = if LOOK.get().0 { COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK } else { COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT };
        if let Ok(p) = self.web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() }) {
            let _ = unsafe { p.SetPreferredColorScheme(v) };
        }
    }
    /// Darken sites that have no dark mode of their own, or stop doing so. The open page follows at once.
    pub fn night(&self) {
        darken(&self.web, NIGHT.get() && self.unlit.borrow().is_empty());
        judge(&self.web, &self.unlit);
    }
    /// Destination folder for downloads. When the folder no longer exists, fall back to the usual one.
    pub fn download_dir(&self, dir: &str) {
        let dir = crate::media::target_dir(dir);
        if let Ok(p) = self.web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() }) {
            let _ = unsafe { p.SetDefaultDownloadFolderPath(&HSTRING::from(dir.as_path())) };
        }
    }
    /// Color behind a page that has not been painted yet.
    pub fn paper(&self, rgb: u32) {
        if let Ok(c) = self.ctl.cast::<ICoreWebView2Controller2>() {
            let v = COREWEBVIEW2_COLOR { A: 255, R: (rgb >> 16) as u8, G: (rgb >> 8) as u8, B: rgb as u8 };
            let _ = unsafe { c.SetDefaultBackgroundColor(v) };
        }
    }
    /// The web engine's main process, for waiting until the engine has really stopped.
    pub fn process(&self) -> u32 {
        let mut pid = 0;
        let _ = unsafe { self.web.BrowserProcessId(&mut pid) };
        pid
    }
    /// Main-frame identifier of this WebView2 instance, used with `GetProcessExtendedInfos`
    /// to resolve the tab's true renderer process PID (instead of `BrowserProcessId`).
    pub fn frame_id(&self) -> u32 {
        let mut fid = 0;
        if let Ok(w20) = self.web.cast::<ICoreWebView2_20>() {
            let _ = unsafe { w20.FrameId(&mut fid) };
        }
        fid
    }
    // The native menu is the only caller that requests a selector. Never accept
    // persistence commands through WebMessageReceived from arbitrary documents.
    pub fn run_element_script(&self, js: &str, pick: Option<(u64, String)>) {
        let done = ExecuteScriptCompletedHandler::create(Box::new(move |_, result| {
            if let Some((id, o)) = &pick {
                let q = serde_json::from_str::<String>(&result).unwrap_or_default();
                post(Ev::EditElements(*id, o.clone(), crate::app::elements::Edit::Block(q)));
            }
            Ok(())
        }));
        let _ = unsafe { self.web.ExecuteScript(&HSTRING::from(js), &done) };
    }

    pub fn source(&self) -> String {
        read(|p| unsafe { self.web.Source(p) })
    }
    pub fn go(&self, url: &str) -> bool {
        self.ours.set(true);
        unsafe { self.web.Navigate(&HSTRING::from(url)).is_ok() }
    }
    pub fn back(&self) {
        let _ = unsafe { self.web.GoBack() };
    }
    pub fn forward(&self) {
        let _ = unsafe { self.web.GoForward() };
    }
    pub fn reload(&self) {
        let _ = unsafe { self.web.Reload() };
    }
    pub fn stop(&self) {
        let _ = unsafe { self.web.Stop() };
    }
    pub fn bounds(&self, r: RECT) {
        if self.bounds.get() != Some(r) && unsafe { self.ctl.SetBounds(r) }.is_ok() {
            self.bounds.set(Some(r));
        }
    }
    pub fn moved(&self) {
        let _ = unsafe { self.ctl.NotifyParentWindowPositionChanged() };
    }
    pub fn focus(&self) {
        let _ = unsafe { self.ctl.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
    }
    pub fn show(&mut self, on: bool) {
        unsafe {
            if on && (self.suspended || self.suspending) {
                // For suspended tabs, restore normal memory target BEFORE resuming & painting
                // so WebView2 resumes at full priority without stalling behind LOW-target throttling.
                self.set_low_memory(false);
                if let Ok(w) = self.web.cast::<ICoreWebView2_3>() {
                    let _ = w.Resume();
                }
                self.suspended = false;
                self.suspending = false;
                let _ = self.ctl.SetIsVisible(true);
                if self.mini.borrow().is_empty() == MINI_MODE.get() {
                    self.sync_mini_mode(MINI_MODE.get());
                }
                return;
            }
            let _ = self.ctl.SetIsVisible(on);
            // Present non-suspended frames first, then restore normal memory target.
            if on {
                self.set_low_memory(false);
            }
        }
    }
    /// Immediately undo a completed `TrySuspend` if the tab became visible or protected while it was in flight.
    pub fn resume_if_needed(&mut self) {
        unsafe {
            if let Ok(w) = self.web.cast::<ICoreWebView2_3>() {
                let _ = w.Resume();
            }
        }
        self.suspended = false;
        self.suspending = false;
    }
    /// A low target keeps scripts running. Only switch when the tab changes state.
    pub fn set_low_memory(&mut self, low: bool) {
        if low == self.low_memory {
            return;
        }
        let level = if low { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW } else { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL };
        if let Ok(w) = self.web.cast::<ICoreWebView2_19>() {
            if unsafe { w.SetMemoryUsageTargetLevel(level) }.is_ok() {
                self.low_memory = low;
            }
        }
    }
    /// Freeze the page's scripts and timers, then ask the engine to release memory.
    /// Actual `suspended` state is confirmed asynchronously via `Ev::Suspended(id, ok)`.
    pub fn suspend(&mut self, id: u64) {
        if self.suspended || self.suspending {
            return;
        }
        unsafe {
            if let Ok(w) = self.web.cast::<ICoreWebView2_3>() {
                let h = TrySuspendCompletedHandler::create(Box::new(move |hr, ok| {
                    post(Ev::Suspended(id, hr.is_ok() && ok));
                    Ok(())
                }));
                if w.TrySuspend(&h).is_ok() {
                    self.suspending = true;
                }
            }
            self.set_low_memory(true);
        }
    }
    /// Discard script memory left over from loading the page. Returns `true` if the async CDP
    /// request was queued (so `Ev::HeapCleaned` will follow when `after.is_some()`).
    pub fn tidy(&self, after: Option<(u64, std::time::Instant)>) -> bool {
        let after = Cell::new(after);
        let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |_, _| {
            if let Some((id, started)) = after.take() {
                post(Ev::HeapCleaned(id, started));
            }
            Ok(())
        }));
        unsafe { self.web.CallDevToolsProtocolMethod(windows::core::w!("HeapProfiler.collectGarbage"), windows::core::w!("{}"), &done) }.is_ok()
    }
    pub fn mute(&self, on: bool) {
        if let Ok(w) = self.web.cast::<ICoreWebView2_8>() {
            let _ = unsafe { w.SetIsMuted(on) };
        }
    }
    pub fn downloads(&self) {
        if let Ok(w) = self.web.cast::<ICoreWebView2_9>() {
            let _ = unsafe { w.OpenDefaultDownloadDialog() };
        }
    }
    pub fn clear_data(&self) {
        unsafe {
            if let Ok(p) = self.web.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile2>()) {
                let _ = p.ClearBrowsingDataAll(&ClearBrowsingDataCompletedHandler::create(Box::new(|_| Ok(()))));
            }
        }
    }
    /// Ask where to save the page, as an HTML file or a single archive.
    pub fn save_page(&self) {
        if let Ok(w) = self.web.cast::<ICoreWebView2_25>() {
            let _ = unsafe { w.ShowSaveAsUI(None) };
        }
    }
    pub fn print(&self) {
        if let Ok(w) = self.web.cast::<ICoreWebView2_16>() {
            let _ = unsafe { w.ShowPrintUI(COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER) };
        }
    }
    /// Match the extensions loaded in the engine with the list (id, folder, on, removed). Extensions that are not
    /// on the list are left alone: they belong to the engine.
    pub fn sync_exts(&self, want: Vec<(String, PathBuf, bool, bool)>) {
        let Ok(p) = self.web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() }).and_then(|p| p.cast::<ICoreWebView2Profile7>()) else {
            return;
        };
        let q = p.clone();
        let done = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |hr, list| {
            hr?;
            let Some(list) = list else { return Ok(()) };
            let mut n = 0;
            unsafe { list.Count(&mut n)? };
            let have: Vec<_> = (0..n).filter_map(|i| unsafe { list.GetValueAtIndex(i) }.ok()).map(|e| (read(|p| unsafe { e.Id(p) }), e)).collect();
            for (id, dir, on, gone) in want {
                let old = have.iter().find(|h| h.0 == id).map(|h| h.1.clone());
                match (old, gone) {
                    (Some(e), true) => {
                        let done = BrowserExtensionRemoveCompletedHandler::create(Box::new(move |hr| {
                            if hr.is_ok() {
                                post(Ev::Ext(ExtEv::Gone(id)));
                            }
                            Ok(())
                        }));
                        let _ = unsafe { e.Remove(&done) };
                    }
                    (None, true) => post(Ev::Ext(ExtEv::Gone(id))),
                    (Some(e), false) => {
                        if flag(|p| unsafe { e.IsEnabled(p) }) != on {
                            let _ = unsafe { e.Enable(on, &BrowserExtensionEnableCompletedHandler::create(Box::new(|_| Ok(())))) };
                        }
                    }
                    (None, false) => {
                        let key = id.clone();
                        let done = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(move |hr, e| {
                            let r = hr.and_then(|_| e.ok_or_else(|| E_POINTER.into())).map(|e| {
                                if !on {
                                    let _ = unsafe { e.Enable(false, &BrowserExtensionEnableCompletedHandler::create(Box::new(|_| Ok(())))) };
                                }
                                on
                            });
                            post(Ev::Ext(ExtEv::Added(id, r)));
                            Ok(())
                        }));
                        if let Err(e) = unsafe { q.AddBrowserExtension(&HSTRING::from(dir.as_path()), &done) } {
                            post(Ev::Ext(ExtEv::Added(key, Err(e))));
                        }
                    }
                }
            }
            Ok(())
        }));
        let _ = unsafe { p.GetBrowserExtensions(&done) };
    }
    /// Load the ad blocker package into this profile, or switch it on or off. `fresh`: its files were replaced.
    pub fn use_blocker(&self, fresh: bool) {
        let Some(dir) = crate::blocker::home() else { return };
        let Ok(p) = self.web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() }).and_then(|p| p.cast::<ICoreWebView2Profile7>()) else {
            return;
        };
        let set = |e: &ICoreWebView2BrowserExtension| {
            if flag(|p| unsafe { e.IsEnabled(p) }) != ADBLOCK.get() {
                let _ = unsafe { e.Enable(ADBLOCK.get(), &BrowserExtensionEnableCompletedHandler::create(Box::new(|_| Ok(())))) };
            }
        };
        let q = p.clone();
        let done = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |hr, list| {
            hr?;
            let Some(list) = list else { return Ok(()) };
            let mut n = 0;
            unsafe { list.Count(&mut n)? };
            let old = (0..n).filter_map(|i| unsafe { list.GetValueAtIndex(i) }.ok()).find(|e| read(|p| unsafe { e.Id(p) }) == crate::blocker::ID);
            match old {
                Some(e) if !fresh => set(&e),
                _ => {
                    let done = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(move |_, e| {
                        e.iter().for_each(set);
                        Ok(())
                    }));
                    unsafe { q.AddBrowserExtension(&HSTRING::from(dir.as_path()), &done)? };
                }
            }
            Ok(())
        }));
        let _ = unsafe { p.GetBrowserExtensions(&done) };
    }
    /// Reload an extension whose folder content was just replaced. `quiet`: only report failures.
    pub fn reload_ext(&self, id: String, dir: &std::path::Path, on: bool, quiet: bool) {
        let r = self.web.cast::<ICoreWebView2_13>().and_then(|w| unsafe { w.Profile() }).and_then(|p| p.cast::<ICoreWebView2Profile7>()).and_then(|p| {
            let key = id.clone();
            let done = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(move |hr, e| {
                if let (Some(e), false) = (e, on) {
                    let _ = unsafe { e.Enable(false, &BrowserExtensionEnableCompletedHandler::create(Box::new(|_| Ok(())))) };
                }
                if !quiet || hr.is_err() {
                    post(Ev::Ext(ExtEv::Reloaded(key, hr)));
                }
                Ok(())
            }));
            unsafe { p.AddBrowserExtension(&HSTRING::from(dir), &done) }
        });
        if let Err(e) = r {
            post(Ev::Ext(ExtEv::Reloaded(id, Err(e))));
        }
    }
    /// Give the isolated worlds of the extensions in `names` a function for running script text. Web pages and
    /// other extensions do not see this function.
    pub fn arm_scripts(&self, names: &[String]) {
        let first = self.armed.borrow().is_empty();
        let new: Vec<String> = names.iter().filter(|n| !self.armed.borrow().contains(n)).cloned().collect();
        if new.is_empty() {
            return;
        }
        self.armed.borrow_mut().extend(new.clone());
        if first {
            let _ = self.hear_scripts();
            if self.workers.get() {
                self.hear_workers(0); // already listening: this only adds the frames
            } else {
                watch_frames(&self.web, "");
            }
        }
        bind_scripts(&self.web, "", &new);
    }

    /// Take over the notifications of the open site's background workers, now and when they start again.
    pub fn hear_workers(&self, id: u64) {
        if !self.workers.replace(true) && self.hear_tells(id).is_err() {
            return;
        }
        let mut kinds = vec![serde_json::json!({ "type": "service_worker" })];
        if !self.armed.borrow().is_empty() {
            kinds.push(serde_json::json!({ "type": "iframe" }));
        }
        let args = serde_json::json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true, "filter": kinds });
        devtools(&self.web, "", "Target.setAutoAttach", args, |_| ());
    }

    fn hear_tells(&self, id: u64) -> Res<()> {
        let mut t = 0i64;
        let live: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<String, String>>> = Default::default();
        unsafe {
            let known = live.clone();
            let come = self.web.GetDevToolsProtocolEventReceiver(windows::core::w!("Target.attachedToTarget"))?;
            come.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |w, a| {
                    let (Some(w), Some(a)) = (w, a) else { return Ok(()) };
                    let v: serde_json::Value = serde_json::from_str(&read(|p| a.ParameterObjectAsJson(p))).unwrap_or_default();
                    if v["targetInfo"]["type"] != "service_worker" {
                        return Ok(());
                    }
                    if let (Some(s), Some(o)) = (v["sessionId"].as_str().map(String::from), v["targetInfo"]["url"].as_str().and_then(crate::note::origin)) {
                        known.borrow_mut().insert(s.clone(), o.into());
                        let w2 = w.clone();
                        devtools(&w, &s.clone(), "Runtime.addBinding", serde_json::json!({ "name": TELL }), move |_| {
                            devtools(&w2, &s, "Runtime.evaluate", serde_json::json!({ "expression": WORKER_JS }), |_| ());
                        });
                    }
                    Ok(())
                })),
                &mut t,
            )?;
            let known = live.clone();
            let gone = self.web.GetDevToolsProtocolEventReceiver(windows::core::w!("Target.detachedFromTarget"))?;
            gone.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, a| {
                    if let Some(a) = a {
                        let v: serde_json::Value = serde_json::from_str(&read(|p| a.ParameterObjectAsJson(p))).unwrap_or_default();
                        known.borrow_mut().remove(v["sessionId"].as_str().unwrap_or_default());
                    }
                    Ok(())
                })),
                &mut t,
            )?;
            let run = self.web.GetDevToolsProtocolEventReceiver(windows::core::w!("Runtime.bindingCalled"))?;
            run.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |w, a| {
                    let (Some(w), Some(a)) = (w, a) else { return Ok(()) };
                    let v: serde_json::Value = serde_json::from_str(&read(|p| a.ParameterObjectAsJson(p))).unwrap_or_default();
                    let session: String = read(|p| a.cast::<ICoreWebView2DevToolsProtocolEventReceivedEventArgs2>().and_then(|a| a.SessionId(p))).into();
                    let (Some(origin), true) = (live.borrow().get(&session).cloned(), v["name"] == TELL) else { return Ok(()) };
                    let m: serde_json::Value = serde_json::from_str(v["payload"].as_str().unwrap_or_default()).unwrap_or_default();
                    let text = |k: &str| m[k].as_str().unwrap_or_default().to_string();
                    if let Some(k) = m["shut"].as_str() {
                        crate::note::withdraw_worker(&origin, k);
                    } else if m["key"].is_string() {
                        let worker = Worker { web: w, session, origin: origin.clone() };
                        post(Ev::Note(crate::note::Message {
                            from: crate::note::From::Worker(id, worker, text("key")),
                            origin,
                            title: text("title"),
                            body: text("body"),
                            tag: text("tag"),
                            silent: m["silent"] == true,
                        }));
                    }
                    Ok(())
                })),
                &mut t,
            )?;
        }
        Ok(())
    }

    fn hear_scripts(&self) -> Res<()> {
        let mut t = 0i64;
        unsafe {
            let docs = Docs::default();
            let run = self.web.GetDevToolsProtocolEventReceiver(windows::core::w!("Runtime.bindingCalled"))?;
            run.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |w, a| {
                    if let (Some(w), Some(a)) = (w, a) {
                        let v: serde_json::Value = serde_json::from_str(&read(|p| a.ParameterObjectAsJson(p))).unwrap_or_default();
                        let from = a.cast::<ICoreWebView2DevToolsProtocolEventReceivedEventArgs2>().map(|a| read(|p| a.SessionId(p))).unwrap_or_default();
                        run_script(&w, from, &v, &docs);
                    }
                    Ok(())
                })),
                &mut t,
            )?;
            // Frames from other sites live in their own process, so they are prepared one by one as they appear.
            let (names, frames) = (self.armed.clone(), self.frames.clone());
            let sub = self.web.GetDevToolsProtocolEventReceiver(windows::core::w!("Target.attachedToTarget"))?;
            sub.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |w, a| {
                    if let (Some(w), Some(a)) = (w, a) {
                        let v: serde_json::Value = serde_json::from_str(&read(|p| a.ParameterObjectAsJson(p))).unwrap_or_default();
                        // DevTools windows and background workers are not frames; see `dress_tools` and `hear_workers`.
                        let frame = v["targetInfo"]["type"] == "iframe";
                        if let (Some(s), true) = (v["sessionId"].as_str(), frame) {
                            frames.borrow_mut().push(s.into());
                            watch_frames(&w, s);
                            bind_scripts(&w, s, &names.borrow());
                        }
                    }
                    Ok(())
                })),
                &mut t,
            )?;
            let frames = self.frames.clone();
            let gone = self.web.GetDevToolsProtocolEventReceiver(windows::core::w!("Target.detachedFromTarget"))?;
            gone.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, a| {
                    if let Some(a) = a {
                        let v: serde_json::Value = serde_json::from_str(&read(|p| a.ParameterObjectAsJson(p))).unwrap_or_default();
                        frames.borrow_mut().retain(|s| v["sessionId"] != s.as_str());
                    }
                    Ok(())
                })),
                &mut t,
            )?;
        }
        Ok(())
    }

    /// Forget that a site may show notifications; it has to ask again.
    pub fn forget_notes(&self, origin: &str) {
        let done = SetPermissionStateCompletedHandler::create(Box::new(|_| Ok(())));
        let _ = unsafe {
            self.web
                .cast::<ICoreWebView2_13>()
                .and_then(|w| w.Profile()?.cast::<ICoreWebView2Profile4>())
                .and_then(|p| p.SetPermissionState(COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS, &HSTRING::from(origin), COREWEBVIEW2_PERMISSION_STATE_DEFAULT, &done))
        };
    }

    /// Give open DevTools windows Madify's colors.
    pub fn dress_tools(&self) {
        let web = self.web.clone();
        devtools(&self.web, "", "Target.getTargets", serde_json::json!({ "filter": [{}] }), move |r| {
            for t in r.iter().filter_map(|r| r["targetInfos"].as_array()).flatten() {
                if t["type"] != "page" || !t["url"].as_str().is_some_and(|u| u.starts_with("devtools://devtools/bundled/")) {
                    continue;
                }
                let w = web.clone();
                devtools(&web, "", "Target.attachToTarget", serde_json::json!({ "targetId": t["targetId"], "flatten": true }), move |r| {
                    let Some(s) = r.and_then(|r| r["sessionId"].as_str().map(String::from)) else { return };
                    let (w2, gone) = (w.clone(), serde_json::json!({ "sessionId": s }));
                    devtools(&w, &s, "Runtime.evaluate", serde_json::json!({ "expression": crate::inspeksi::script() }), move |_| {
                        devtools(&w2, "", "Target.detachFromTarget", gone, |_| ());
                    });
                });
            }
        });
    }

    /// Measure an extension page's content after `wait` milliseconds.
    pub fn measure(&self, wait: u32) {
        let js = format!(
            "new Promise(r=>setTimeout(()=>{{const b=document.body,s=getComputedStyle(b),n=x=>parseFloat(x)||0;\
             r([Math.ceil(Math.max(b.offsetWidth,b.scrollWidth)+n(s.marginLeft)+n(s.marginRight)),\
             Math.ceil(Math.max(b.offsetHeight,b.scrollHeight)+n(s.marginTop)+n(s.marginBottom))])}},{wait}))"
        );
        let ask = serde_json::json!({ "expression": js, "awaitPromise": true, "returnByValue": true });
        let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |_, r| {
            let v: serde_json::Value = serde_json::from_str(&r).unwrap_or_default();
            let v = &v["result"]["value"];
            if let (Some(w), Some(h)) = (v[0].as_i64(), v[1].as_i64()) {
                post(Ev::Ext(ExtEv::Size(w as i32, h as i32)));
            }
            Ok(())
        }));
        let _ = unsafe { self.web.CallDevToolsProtocolMethod(windows::core::w!("Runtime.evaluate"), &HSTRING::from(ask.to_string()), &done) };
    }
    /// Move the page's video to a small always-on-top window, or bring it back.
    pub fn pip(&self, id: u64) {
        let ask = serde_json::json!({ "expression": PIP_JS, "userGesture": true, "awaitPromise": true, "returnByValue": true });
        let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |_, r| {
            let v: serde_json::Value = serde_json::from_str(&r).unwrap_or_default();
            post(Ev::Pip(id, v["result"]["value"].as_str() == Some("on"), v["result"]["value"].as_str() == Some("off")));
            Ok(())
        }));
        let _ = unsafe { self.web.CallDevToolsProtocolMethod(windows::core::w!("Runtime.evaluate"), &HSTRING::from(ask.to_string()), &done) };
    }
    /// Reader Mode: reduce the page to a clean article column, or restore it.
    pub fn reader(&self, dark: bool) {
        let js = READER_JS.replace("__DARK__", if dark { "1" } else { "0" });
        let ask = serde_json::json!({ "expression": js, "userGesture": true, "returnByValue": true });
        let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(())));
        let _ = unsafe { self.web.CallDevToolsProtocolMethod(windows::core::w!("Runtime.evaluate"), &HSTRING::from(ask.to_string()), &done) };
    }
    /// Ask whether this page is a long read that suits Reader Mode.
    pub fn ask_readable(&self, id: u64) {
        // Not ExecuteScript: WebView2 counts that as a user gesture, which would let the site play sound.
        let ask = serde_json::json!({ "expression": READABLE_JS, "returnByValue": true });
        devtools(&self.web, "", "Runtime.evaluate", ask, move |r| {
            post(Ev::Readable(id, r.is_some_and(|r| r["result"]["value"] == true)));
        });
    }
    /// Ask the page which videos and sounds it contains.
    pub fn ask_media(&self, id: u64) {
        let ask = serde_json::json!({ "expression": crate::media::PAGE_JS, "returnByValue": true });
        devtools(&self.web, "", "Runtime.evaluate", ask, move |r| {
            post(Ev::MediaPage(id, r.map(|mut r| r["result"]["value"].take()).unwrap_or_default()));
        });
    }
    /// Cookies this tab would send to `url`, as a `Cookie` header.
    pub fn cookies_for(&self, url: &str, done: impl FnOnce(String) + 'static) {
        let done = std::rc::Rc::new(Cell::new(Some(done)));
        let once = done.clone();
        let answer = GetCookiesCompletedHandler::create(Box::new(move |_, list| {
            let mut out = Vec::new();
            if let Some(list) = list {
                let mut n = 0;
                unsafe { list.Count(&mut n)? };
                for i in 0..n {
                    let c = unsafe { list.GetValueAtIndex(i)? };
                    out.push(format!("{}={}", read(|p| unsafe { c.Name(p) }), read(|p| unsafe { c.Value(p) })));
                }
            }
            if let Some(f) = once.take() {
                f(out.join("; "));
            }
            Ok(())
        }));
        let sent = self.web.cast::<ICoreWebView2_2>().and_then(|w| unsafe { w.CookieManager()?.GetCookies(&HSTRING::from(url), &answer) });
        if sent.is_err() {
            if let Some(f) = done.take() {
                f(String::new());
            }
        }
    }
    pub fn zoom_now(&self) -> f64 {
        let mut z = 1.0;
        let _ = unsafe { self.ctl.ZoomFactor(&mut z) };
        z
    }
    pub fn zoom(&self, step: f64) {
        self.zoom_to(if step == 0.0 { 1.0 } else { (self.zoom_now() + step).clamp(0.3, 4.0) });
    }
    pub fn zoom_to(&self, z: f64) {
        if (self.zoom_now() - z).abs() > 0.004 {
            let _ = unsafe { self.ctl.SetZoomFactor(z) };
        }
    }
}

/// A playing video comes first, then the largest one. Frames from other sites are out of reach.
/// Is the page dark on its own? Looks at the background behind points spread over the window. The colors read here
/// are the site's own, also while the page is being darkened.
const DARK_JS: &str = r#"(()=>{const d=document,E=d.documentElement,C=e=>getComputedStyle(e),W=innerWidth,H=innerHeight;
if(!d.body||!W||!H)return null;
const base=C(E).colorScheme.includes('dark')&&matchMedia('(prefers-color-scheme:dark)').matches;
let n=0,k=0;
for(let i=1;i<8;i++)for(let j=1;j<6;j++){let e=d.elementFromPoint(W*i/8,H*j/6),v=base;
if(e&&/^(IMG|VIDEO|CANVAS|IFRAME|svg)$/.test(e.tagName))continue;
for(;e;e=e.parentElement){const s=C(e),m=s.backgroundColor.match(/^rgba?\(([\d.]+), ([\d.]+), ([\d.]+)(?:, ([\d.]+))?/);
if(m&&(m[4]===undefined||+m[4]>.5)){v=.2126*m[1]+.7152*m[2]+.0722*m[3]<80;break}
if(s.backgroundImage!=='none'){v=null;break}}
if(v!==null){n++;if(v)k++}}
return n>4?k/n>=.8:null})()"#;
const READABLE_JS: &str = r#"(()=>{let n=0;for(const p of document.querySelectorAll('p,pre')){const l=(p.textContent||'').trim().length;if(l<140||p.closest('li')||!p.offsetHeight)continue;n+=Math.sqrt(l-140);if(n>20)return true;}return false;})()"#;

/// Hold media until the user touches the page: `play()` is rejected, like Chrome's rule for video with sound, and
/// media started by the `autoplay` attribute is paused at once.
const STILL_JS: &str = r#"(()=>{let on=false;const ok=()=>on||(on=!!navigator.userActivation&&navigator.userActivation.isActive);
for(const n of ['pointerdown','pointerup','keydown'])addEventListener(n,e=>{if(e.isTrusted&&e.key!=='Escape')on=true;},true);
const P=HTMLMediaElement.prototype,real=P.play;
P.play=function play(){return ok()?real.apply(this,arguments):Promise.reject(new DOMException("play() failed because the user didn't interact with the document first.",'NotAllowedError'));};
document.addEventListener('play',e=>{if(!ok()&&e.target instanceof HTMLMediaElement)e.target.pause();},true);})()"#;

const READER_JS: &str = r#"(()=>{try{const ID='__madify_reader__';
const old=document.getElementById(ID);
if(old){old.remove();document.documentElement.style.overflow='';return 'off';}
const score=e=>{let n=0;for(const p of e.querySelectorAll('p')){const t=(p.innerText||'').trim();if(t.length>20)n+=t.length;}return n;};
let best=document.querySelector('article')||document.querySelector('main');
if(!best||score(best)<400){let b=null,s=0;for(const e of document.querySelectorAll('article,main,section,div')){const v=score(e);if(v>s){s=v;b=e;}}if(b&&s>=400)best=b;}
if(!best||score(best)<200)return 'none';
const title=(document.querySelector('h1')||{}).innerText||document.title||'';
const art=best.cloneNode(true);
art.querySelectorAll('script,style,noscript,iframe,form,button,input,nav,aside,footer,header,[role=navigation],[aria-hidden=true]').forEach(x=>x.remove());
const dark=__DARK__;const bg=dark?'#15110f':'#faf7f2',fg=dark?'#e8e3dc':'#20242c',lk=dark?'#ff9a5a':'#c23a2b';
const wrap=document.createElement('div');wrap.id=ID;
wrap.setAttribute('style',`position:fixed;inset:0;z-index:2147483647;overflow:auto;background:${bg};color:${fg};`);
const col=document.createElement('div');
col.setAttribute('style','max-width:720px;margin:0 auto;padding:64px 24px 120px;font:19px/1.7 Georgia,\'Times New Roman\',serif;');
const h=document.createElement('h1');h.textContent=title;h.setAttribute('style',`font:700 34px/1.25 Georgia,serif;margin:0 0 28px;color:${fg};`);
col.appendChild(h);
const body=document.createElement('div');body.innerHTML=art.innerHTML;
body.querySelectorAll('*').forEach(e=>{e.style.maxWidth='100%';e.removeAttribute('class');e.removeAttribute('width');e.removeAttribute('height');});
body.querySelectorAll('img').forEach(i=>i.setAttribute('style','max-width:100%;height:auto;border-radius:8px;margin:16px 0;display:block;'));
body.querySelectorAll('a').forEach(a=>a.style.color=lk);
col.appendChild(body);wrap.appendChild(col);
document.documentElement.style.overflow='hidden';document.body.appendChild(wrap);
wrap.addEventListener('keydown',e=>{if(e.key==='Escape'){wrap.remove();document.documentElement.style.overflow='';}});
return 'on';}catch(e){return String(e);}})()"#;

const PIP_JS: &str = r#"(async()=>{const all=[];const walk=d=>{all.push(...d.querySelectorAll('video'));
for(const f of d.querySelectorAll('iframe')){try{if(f.contentDocument)walk(f.contentDocument)}catch{}}};walk(document);
const on=all.map(v=>v.ownerDocument).find(d=>d.pictureInPictureElement);
if(on){await on.exitPictureInPicture();return 'off'}
const size=v=>v.clientWidth*v.clientHeight;
const v=all.filter(v=>v.readyState>0).sort((a,b)=>(a.paused-b.paused)||size(b)-size(a))[0];
if(!v)return 'none';v.disablePictureInPicture=false;
try{await v.requestPictureInPicture();return 'on'}catch(e){return String(e)}})()"#;

/// The page side of the ad blocker, Brave style: hide common ad units on EVERY site, and on YouTube remove video
/// ads from the player API response (adPlacements/adSlots/playerAds) before the player reads it, then skip any ad
/// that still slipped through. Spotify audio ads cannot be removed from here because they are mixed with the music
/// in the same channel; its ad slots are hidden.
const ADCLEAN: &str = r#"(()=>{try{
var h=location.hostname,yt=/(^|\.)youtube(-nocookie)?\.com$/.test(h),sp=/(^|\.)spotify\.com$/.test(h);
if(yt){
 var scrub=function(o){if(!o||typeof o!=="object")return o;delete o.adPlacements;delete o.adSlots;delete o.playerAds;delete o.adBreakHeartbeatParams;if(o.playerResponse)scrub(o.playerResponse);return o;};
 var has=function(r){return r&&typeof r==="object"&&(r.adPlacements||r.adSlots||r.playerAds||r.playerResponse);};
 try{var _y;Object.defineProperty(window,"ytInitialPlayerResponse",{configurable:true,get:function(){return _y;},set:function(v){try{scrub(v);}catch(e){}_y=v;}});}catch(e){}
 try{var JP=JSON.parse;JSON.parse=function(){var r=JP.apply(this,arguments);try{if(has(r))scrub(r);}catch(e){}return r;};}catch(e){}
 try{var RJ=Response.prototype.json;Response.prototype.json=function(){return RJ.apply(this,arguments).then(function(r){try{if(has(r))scrub(r);}catch(e){}return r;});};}catch(e){}
}
if(sp){
 try{var AD=/\/(ads|ad-logic|gabo-receiver-service|slots)\b/i,F=window.fetch;window.fetch=function(u){try{var s=typeof u==="string"?u:(u&&u.url)||"";if(AD.test(s))return Promise.resolve(new Response("{}",{status:200,headers:{"content-type":"application/json"}}));}catch(e){}return F.apply(this,arguments);};}catch(e){}
}
var css='ins.adsbygoogle,.adsbygoogle,[data-ad-client],[data-ad-slot],[id^="google_ads_"],[id^="div-gpt-ad"],[id^="gpt-"],iframe[src*="googlesyndication"],iframe[src*="doubleclick"],iframe[src*="adservice"],iframe[src*="/ads/"],.ad-banner,.ad-container,.ad-wrapper,.ad-slot,.adslot,.advertisement,[class*="sponsored-"]{display:none!important}';
if(yt)css+=' .video-ads,.ytp-ad-module,.ytp-ad-overlay-container,.ytp-ad-image-overlay,.ytp-ad-player-overlay,.ytp-ad-player-overlay-layout,ytd-ad-slot-renderer,ytd-in-feed-ad-layout-renderer,ytd-banner-promo-renderer,ytd-promoted-sparkles-web-renderer,ytd-display-ad-renderer,ytd-companion-slot-renderer,#masthead-ad,#player-ads,ytmusic-mealbar-promo-renderer,ytd-ad-inline-playback-meta-block{display:none!important}';
if(sp)css+=' [data-testid="ad-slot-container"],[data-testid="hpto-container"],.ad-container,[aria-label="Advertisement"]{display:none!important}';
// The style sheet is in place before the page is first painted, so the layout is not recomputed later.
var sheet=null;try{sheet=new CSSStyleSheet();sheet.replaceSync(css);}catch(e){sheet=null;}
var mount=function(){try{if(sheet){var l=document.adoptedStyleSheets;if(l.indexOf(sheet)<0)document.adoptedStyleSheets=[].concat(Array.from(l),sheet);return;}}catch(e){}
try{var root=document.head||document.documentElement;if(!root||document.getElementById("mad-ad-css"))return;var s=document.createElement("style");s.id="mad-ad-css";s.textContent=css;root.appendChild(s);}catch(e){}};
mount();try{document.addEventListener("DOMContentLoaded",mount);}catch(e){}
if(yt){
 var adTimer=0,obs=null;
 var skip=function(){try{if(document.hidden)return;mount();var p=document.querySelector(".html5-video-player"),v=document.querySelector("video");
  if(p&&p.classList.contains("ad-showing")){if(v&&isFinite(v.duration)&&v.duration>0){try{v.currentTime=v.duration;v.muted=true;}catch(e){}}var b=document.querySelector(".ytp-ad-skip-button,.ytp-ad-skip-button-modern,.ytp-skip-ad-button,.ytp-ad-skip-button-container button");if(b)b.click();if(!adTimer)adTimer=setInterval(skip,250);}
  else if(adTimer){clearInterval(adTimer);adTimer=0;}
  var o=document.querySelector(".ytp-ad-overlay-close-button,.ytp-ad-overlay-close-container button");if(o)o.click();}catch(e){}};
 var attach=function(){try{var p=document.querySelector(".html5-video-player");if(p&&!obs){obs=new MutationObserver(skip);obs.observe(p,{attributes:true,attributeFilter:["class"]});skip();return true;}}catch(e){}return false;};
 document.addEventListener("DOMContentLoaded",function(){if(!attach()){var tries=0,t=setInterval(function(){if(attach()||++tries>20)clearInterval(t);},500);}});
 document.addEventListener("yt-navigate-finish",function(){mount();if(!obs)attach();skip();});
 document.addEventListener("visibilitychange",function(){if(document.hidden&&adTimer){clearInterval(adTimer);adTimer=0;}else if(!document.hidden){mount();skip();}});
}else{
 // Adopted stylesheets persist without periodic polling; remount only on visibility change.
 document.addEventListener("visibilitychange",function(){if(!document.hidden)mount();});
}
}catch(e){}})()"#;

/// Removes the "turn off your ad blocker" layer that covers a page. Only a short layer that floats over the middle of
/// the window and says so is touched, and only in the first half minute. Then the page can be scrolled and read again.
const WALL_JS: &str = r#"(()=>{if(top!==self||!/^https?:$/.test(location.protocol))return;
const says=t=>t.length<900&&/ad[\s-]?block|pemblokir iklan/i.test(t)&&/disabl|turn(ed|ing)? off|allow|whitelist|enabled|detect|matikan|nonaktif|izinkan/i.test(t);
let n=0,opened=false,timer=0;
const look=()=>{if(document.hidden)return;try{
const W=innerWidth,H=innerHeight;
for(let i=0;i<4;i++){
let e=document.elementFromPoint(W/2,H/2),layer=null;
for(;e&&e!==document.body&&e!==document.documentElement;e=e.parentElement)if(getComputedStyle(e).position==='fixed')layer=e;
if(!layer||layer.querySelector('input[type=password]'))break;
const t=(layer.innerText||'').trim(),b=layer.getBoundingClientRect();
if(!says(t)&&!(opened&&!t&&b.width>=W*.9&&b.height>=H*.9&&!layer.querySelector('video,iframe,canvas,img')))break;
layer.style.setProperty('display','none','important');opened=true}
if(opened&&!document.getElementById('mad-open')){const s=document.createElement('style');s.id='mad-open';
s.textContent='html,body{overflow:auto!important}body,body>*{filter:none!important}';document.head.appendChild(s)}
}catch(e){}if(++n<30)timer=setTimeout(look,1000);else document.removeEventListener("visibilitychange",resume)};
const resume=()=>{clearTimeout(timer);if(!document.hidden)timer=setTimeout(look,300)};
addEventListener('DOMContentLoaded',()=>{document.addEventListener("visibilitychange",resume);resume()},{once:true})})()"#;

/// The engine reports only notifications made by the page. Pages that ask their service worker to show one get the same
/// kind, so that it reaches Windows as well.
const NOTE_JS: &str = r#"(()=>{const P=window.ServiceWorkerRegistration&&ServiceWorkerRegistration.prototype,N=window.Notification;
if(!P||!N||!P.showNotification)return;const show=P.showNotification,list=P.getNotifications,mine=new Set;
P.showNotification=function showNotification(title,o){if(!arguments.length||N.permission!=='granted')return show.apply(this,arguments);
return new Promise((ok,no)=>{let n;try{const {actions,...rest}=o||{};n=new N(title,rest)}catch(e){return no(e)}
mine.add(n);n.addEventListener('show',()=>ok());n.addEventListener('error',()=>{mine.delete(n);no(new TypeError('The notification could not be shown.'))});
n.addEventListener('close',()=>mine.delete(n))})};
P.getNotifications=async function getNotifications(f){const all=await list.apply(this,arguments);return all.concat([...mine].filter(n=>!f||!f.tag||n.tag===f.tag))}})()"#;

// Event-driven anti-popunder guard (zero polling, zero MutationObserver).
// Blocks click-borrowed `window.open`, detached/synthetic `<a target="_blank">.click()`,
// hidden `<form target="_blank">.submit()`, and invisible clickjack overlays while preserving
// real links, OAuth/sign-in dialogs (sized popups on interactive buttons), and file downloads.
const POPUP_GUARD: &str = r#"(()=>{
    const open = window.open;
    let lastTs = -1, lastEl = null;
    const isSelfTarget = t => /^_(self|top|parent)$/i.test(String(t || '').trim());
    const isLinkNewTab = t => { const s = String(t || '').trim(); return !!s && !isSelfTarget(s); };
    const hasDialogFeatures = f => /\b(?:width|height|popup)\s*=/i.test(String(f || ''));
    const isControl = el => !!el?.closest?.('a[href],area[href],button,[role="button"],input[type="button"],input[type="submit"],[role="menuitem"]');
    const resolveUrl = u => { try { return new URL(String(u || ''), document.baseURI); } catch { return null; } };
    const isSameOrigin = u => { const r = resolveUrl(u); return !!r && (r.protocol === 'http:' || r.protocol === 'https:') && r.origin === location.origin; };
    const isBlankOrJs = u => { const s = String(u == null ? '' : u).trim(); return !s || /^about:blank$/i.test(s) || /^javascript:/i.test(s); };
    const isRedirectPath = u => { const r = resolveUrl(u); return !!r && /\/(?:out|go|click|redirect|aff|pop|ads?)(?:\/|\?|$)/i.test(r.pathname); };
    const isTransparentBg = bg => !bg || bg === 'transparent' || /^rgba\(\s*\d+\s*,\s*\d+\s*,\s*\d+\s*,\s*0(?:\.0+)?\s*\)$/i.test(bg);
    const isClickjackOverlay = link => {
        if (!link || typeof getComputedStyle !== 'function') return false;
        try {
            const cs = getComputedStyle(link);
            if (parseFloat(cs.opacity) < 0.08 || cs.visibility === 'hidden') return true;
            if (cs.position === 'fixed' || cs.position === 'absolute') {
                const r = typeof link.getBoundingClientRect === 'function' ? link.getBoundingClientRect() : null;
                if (!r) return false;
                const noContent = (!link.querySelector || !link.querySelector('img,svg,picture,canvas')) && (link.textContent || '').trim().length < 3;
                const clearBg = (!cs.backgroundImage || cs.backgroundImage === 'none') && isTransparentBg(cs.backgroundColor);
                const vw = window.innerWidth || 1280, vh = window.innerHeight || 720;
                const huge = (r.width >= vw * 0.5 && r.height >= vh * 0.45) || (r.width * r.height >= vw * vh * 0.25);
                const playerTrap = r.width >= 200 && r.height >= 120 && parseFloat(cs.zIndex || '0') >= 10;
                if (noContent && clearBg && (huge || playerTrap)) return true;
            }
        } catch {}
        return false;
    };
    const track = e => { if (e.isTrusted) { lastTs = performance.now(); lastEl = e.target; } };
    for (const type of ['pointerdown', 'keydown', 'click']) addEventListener(type, track, true);

    window.open = function(url, target, features, ...args) {
        if (isSelfTarget(target)) return open.call(window, url, target, features, ...args);
        const fresh = lastTs >= 0 && (performance.now() - lastTs) <= 1000 && navigator.userActivation?.isActive;
        if (!fresh) return null;
        if (isBlankOrJs(url)) {
            if (mode !== 'popups' && hasDialogFeatures(features) && isControl(lastEl)) {
                return open.call(window, url, target, features, ...args);
            }
            return null;
        }
        const resolved = resolveUrl(url);
        const link = lastEl?.closest?.('a[href],area[href]');
        if (link && resolved && resolved.href === link.href && !isClickjackOverlay(link)) {
            return open.call(window, url, target, features, ...args);
        }
        if (mode !== 'popups' && isControl(lastEl)) {
            if (hasDialogFeatures(features)) return open.call(window, url, target, features, ...args);
            if (isSameOrigin(url) && !isRedirectPath(url)) return open.call(window, url, target, features, ...args);
        }
        return null;
    };

    addEventListener('click', e => {
        const link = e.target?.closest?.('a[href],area[href]');
        if (!link || !isLinkNewTab(link.target)) return;
        if (!e.isTrusted) {
            if (link.hasAttribute?.('download')) return;
            e.preventDefault();
            e.stopImmediatePropagation?.();
            return;
        }
        if (!isSameOrigin(link.href) && isClickjackOverlay(link)) {
            e.preventDefault();
            e.stopImmediatePropagation?.();
            try { link.style.pointerEvents = 'none'; } catch {}
        }
    }, true);

    const guardProtoClick = Ctor => {
        const proto = Ctor && Ctor.prototype;
        if (!proto || typeof proto.click !== 'function') return;
        const orig = proto.click;
        proto.click = function(...args) {
            if (isLinkNewTab(this.target) && !this.hasAttribute?.('download')) {
                if (!this.isConnected || !isSameOrigin(this.href || '')) return;
            }
            return orig.apply(this, args);
        };
    };
    guardProtoClick(typeof HTMLAnchorElement !== 'undefined' && HTMLAnchorElement);
    guardProtoClick(typeof HTMLAreaElement !== 'undefined' && HTMLAreaElement);

    if (typeof HTMLFormElement !== 'undefined' && typeof HTMLFormElement.prototype.submit === 'function') {
        const origSubmit = HTMLFormElement.prototype.submit;
        HTMLFormElement.prototype.submit = function(...args) {
            if (isLinkNewTab(this.target)) {
                const action = this.getAttribute?.('action') || this.action || location.href;
                if (!this.isConnected || !isSameOrigin(action)) return;
            }
            return origSubmit.apply(this, args);
        };
    }
})()"#;

/// The engine does not say how a new tab was asked for. This tells it before the click ends: the middle button, or Ctrl
/// with the left one, opens a link in the background; with Shift the new tab comes to the front, as in Chrome.
const BEHIND_JS: &str = r#"(()=>{const w=window.chrome&&chrome.webview;if(!w)return;const send=w.postMessage.bind(w);let was=0;
addEventListener('mousedown',e=>{if(!e.isTrusted)return;
const b=+(!e.shiftKey&&(e.button===1||e.button===0&&e.ctrlKey));if(b||was)send({__madify_back:b});was=b},true)})()"#;

/// Ctrl+S that the page has no use for. The last word is only known at the very end of the event, so the listener that
/// decides is added while the event is under way.
const KEYS_JS: &str = r#"(()=>{const w=window.chrome&&chrome.webview;if(!w)return;const send=w.postMessage.bind(w);
addEventListener('keydown',e=>{if(!e.isTrusted||e.repeat||!e.ctrlKey||e.shiftKey||e.altKey||e.metaKey||e.keyCode!==83)return;
const last=x=>{if(x===e&&!e.defaultPrevented){e.preventDefault();send({__madify_save:1})}};
addEventListener('keydown',last);setTimeout(()=>removeEventListener('keydown',last))},true)})()"#;

/// Event-driven compact layout CSS for Work Mini Mode on YouTube (Home/Search/Watch/Shorts) and TikTok.
/// Uses zero polling and zero MutationObserver; removes all injected styles and tags cleanly on `MINI_CSS_OFF_JS`.
const MINI_CSS_JS: &str = r#"(()=>{try{
const ID='hyun-mini-style';
const untag=()=>{
  if(!document.querySelectorAll)return;
  for(const el of document.querySelectorAll('[data-hyun-mini-hide]'))el.removeAttribute('data-hyun-mini-hide');
  for(const el of document.querySelectorAll('[data-hyun-mini-full]'))el.removeAttribute('data-hyun-mini-full');
};
const tagTikTok=()=>{
  untag();
  if(!document.querySelectorAll||typeof getComputedStyle!=='function')return;
  const vw=window.innerWidth||0,vh=window.innerHeight||0;
  if(!vw||!vh)return;
  for(const el of document.querySelectorAll('div,nav,aside,section')){
    if(!el||!el.getBoundingClientRect)continue;
    const r=el.getBoundingClientRect();
    if(r.width>=44&&r.width<=Math.min(260,vw*0.48)&&r.left<=6&&r.height>=vh*0.45){
      const cs=getComputedStyle(el);
      if((cs.position==='fixed'||cs.position==='sticky'||r.top<=80)&&(el.tagName==='NAV'||el.tagName==='ASIDE'||(el.querySelector&&el.querySelector('a[href="/"],a[href*="/foryou"],a[href*="/explore"],a[aria-label*="TikTok"],[data-e2e*="nav"],[data-e2e*="tiktok-logo"]')))){
        el.setAttribute('data-hyun-mini-hide','1');
      }
    }
    if(r.width>=vw*0.45){
      const cs=getComputedStyle(el);
      const ml=parseFloat(cs.marginLeft)||0,pl=parseFloat(cs.paddingLeft)||0;
      if((ml>=44&&ml<=280)||(pl>=44&&pl<=280)){
        el.setAttribute('data-hyun-mini-full','1');
      }
    }
  }
};
const apply=()=>{
  const h=(location.hostname||'').toLowerCase(),p=location.pathname||'';
  let css='';
  let isTT=false;
  if(/(^|\.)youtube\.com$/.test(h)){
    if(/^\/watch/.test(p)){
      css='#masthead-container,#frosted-glass,#comments,#chat,ytd-mini-guide-renderer,tp-yt-app-drawer,#guide,ytd-miniplayer,ytd-merch-shelf-renderer,#bottom-row.ytd-watch-metadata,ytd-watch-metadata #description{display:none!important}'
        +'html,body{margin:0!important;padding:0!important;overflow-x:hidden!important;overflow-y:auto!important}'
        +'ytd-app{--ytd-toolbar-height:0px!important;--ytd-masthead-height:0px!important;--ytd-mini-guide-width:0px!important}'
        +'#page-manager,ytd-watch-flexy{margin:0!important;padding:0!important}'
        +'#columns.ytd-watch-flexy{display:flex!important;flex-direction:column!important;margin:0!important;padding:0!important;max-width:100vw!important}'
        +'#primary.ytd-watch-flexy,#primary-inner,#secondary.ytd-watch-flexy,#secondary-inner{width:100vw!important;max-width:100vw!important;min-width:0!important;margin:0!important;padding:0!important}'
        +'#full-bleed-container:not(:has(#movie_player)),#player-full-bleed-container:not(:has(#movie_player)),#player.ytd-watch-flexy:not(:has(#movie_player)){display:none!important;height:0!important;min-height:0!important}'
        +'#full-bleed-container:has(#movie_player),#player-full-bleed-container:has(#movie_player),#player.ytd-watch-flexy:has(#movie_player),#player-container-outer:has(#movie_player),#player-container-inner:has(#movie_player),#player-container:has(#movie_player),#ytd-player:has(#movie_player),#ytd-player>#container:has(#movie_player),#movie_player{width:100vw!important;max-width:100vw!important;min-width:0!important;height:100vh!important;min-height:100vh!important;max-height:100vh!important;margin:0!important;padding:0!important;position:relative!important;left:0!important;top:0!important;border-radius:0!important;transform:none!important;contain:none!important;overflow:hidden!important;background:#000!important}'
        +'#movie_player .html5-video-container{position:absolute!important;inset:0!important;width:100%!important;height:100%!important;overflow:hidden!important}'
        +'#movie_player video.html5-main-video,#movie_player video{position:absolute!important;inset:0!important;width:100%!important;height:100%!important;left:0!important;top:0!important;object-fit:cover!important}'
        +'#movie_player .ytp-right-controls,#movie_player .ytp-right-controls-left,#movie_player .ytp-right-controls-right,#movie_player .ytp-chrome-top,#movie_player .ytp-gradient-top,#movie_player .ytp-ce-element,#movie_player .iv-branding{display:none!important}'
        +'#movie_player:not(:hover) .ytp-chrome-bottom,#movie_player:not(:hover) .ytp-gradient-bottom{opacity:0!important;pointer-events:none!important}'
        +'#below.ytd-watch-flexy{margin:0!important;padding:6px 8px!important}'
        +'ytd-watch-metadata{margin:0 0 6px 0!important;padding:0!important}'
        +'ytd-watch-metadata h1{font-size:14px!important;line-height:1.25!important}'
        +'#related{margin:0!important;padding:4px 8px!important}';
    }else if(/^\/shorts/.test(p)){
      css='#masthead-container,#frosted-glass,ytd-mini-guide-renderer,tp-yt-app-drawer,#guide,ytd-miniplayer{display:none!important}'
        +'#page-manager{margin-top:0!important;margin-left:0!important}'
        +'ytd-shorts,#shorts-container{position:fixed!important;inset:0!important;width:100vw!important;height:100vh!important;padding:0!important;margin:0!important}'
        +'ytd-reel-video-renderer{height:100vh!important;max-height:100vh!important}';
    }else{
      css='ytd-mini-guide-renderer,tp-yt-app-drawer,#guide,#guide-button,#end,#voice-search-button,#country-code,#frosted-glass,ytd-feed-filter-chip-bar-renderer,#chips-wrapper,#header.ytd-rich-grid-renderer,ytd-banner-promo-renderer,ytd-statement-banner-renderer{display:none!important;height:0!important}'
        +'ytd-app{--ytd-toolbar-height:34px!important;--ytd-masthead-height:34px!important;--ytd-mini-guide-width:0px!important}'
        +'#masthead-container,ytd-masthead,#container.ytd-masthead{height:34px!important;min-height:34px!important;max-height:34px!important}'
        +'#container.ytd-masthead{padding:0 6px!important;gap:4px!important}'
        +'#start.ytd-masthead{margin:0!important;flex:0 0 auto!important}'
        +'#center.ytd-masthead{margin:0 4px!important;flex:1 1 auto!important;min-width:0!important}'
        +'ytd-searchbox,#search-form{margin:0!important;max-width:100%!important}'
        +'#page-manager,ytd-app{margin-left:0!important}'
        +'#page-manager{margin-top:34px!important;padding-top:0!important}'
        +'ytd-browse,ytd-two-column-browse-results-renderer,#primary.ytd-two-column-browse-results-renderer,ytd-rich-grid-renderer,#contents.ytd-rich-grid-renderer{margin-top:0!important;padding-top:0!important}'
        +'ytd-rich-grid-renderer{--ytd-rich-grid-items-per-row:2!important;--ytd-rich-grid-item-margin:6px!important;--ytd-rich-grid-gutter-margin:6px!important}'
        +'ytd-rich-item-renderer{margin-bottom:8px!important}';
    }
  }else if(/(^|\.)tiktok\.com$/.test(h)){
    isTT=true;
    const isExplore=/^\/explore/.test(p);
    css='[data-hyun-mini-hide="1"],[class*="DivHeaderContainer"],[class*="HeaderContainer"],[data-e2e="nav-side-bar"],[class*="SideNav"],[class*="side-nav"],[class*="DivSideNav"],[class*="DivLeftContainer"],[class*="DivBanner"],[class*="DivPromoBanner"],[class*="DivFooter"],[class*="DivFloatingButton"],[class*="DivFixedBottom"],[class*="DivNavigationContainer"],[class*="DivGetApp"],[data-e2e="ad-cta"],aside{display:none!important}'
      +'html,body,#app,[data-hyun-mini-full="1"],[class*="DivBodyContainer"],[class*="DivMainContainer"],[class*="DivColumnListContainer"],[class*="DivOneColumnContainer"],[id^="main-content-"],main{margin:0!important;padding:0!important;left:0!important;width:100vw!important;max-width:100vw!important;gap:0!important}'
      +(isExplore
        ? '[class*="CategoryList"],[data-e2e="explore-category-list"]{padding:2px 4px!important;margin:0!important;min-height:0!important}video{max-width:100vw!important;max-height:100vh!important;object-fit:cover!important}'
        : 'html,body,#app{background:#000!important}'
          +'article:has(video),[data-e2e="recommend-list-item-container"],article:has(video) div:has(video),[data-e2e="recommend-list-item-container"] div:has(video){margin:0!important;padding:0!important;left:0!important;top:0!important;width:100vw!important;max-width:100vw!important;height:100vh!important;min-height:100vh!important;max-height:100vh!important;border-radius:0!important;box-sizing:border-box!important}'
          +'video{position:absolute!important;inset:0!important;width:100%!important;height:100%!important;max-width:100vw!important;max-height:100vh!important;object-fit:cover!important}'
          +'[data-e2e="video-desc"],[data-e2e="video-author-uniqueid"],[data-e2e="browse-username"],[data-e2e="video-music"],[data-e2e="browse-music"],[data-e2e="feed-follow"],[data-e2e="ad-cta"],button[data-e2e*="follow"],div:has(>a[href^="/@"]):not(:has(video)):not(:has([data-e2e="like-icon"])),div:has([data-e2e="video-desc"]):not(:has(video)):not(:has([data-e2e="like-icon"])),div:has([data-e2e="video-author-uniqueid"]):not(:has(video)):not(:has([data-e2e="like-icon"])),div:has([data-e2e="video-music"]):not(:has(video)):not(:has([data-e2e="like-icon"])){display:none!important}'
          +'body:not(:hover) article:has(video) *:not(video):not(:has(video)),body:not(:hover) [data-e2e="recommend-list-item-container"] *:not(video):not(:has(video)){opacity:0!important;pointer-events:none!important;transition:opacity .15s ease!important}'
          +'body:hover article:has(video) *:not(video):not(:has(video)),body:hover [data-e2e="recommend-list-item-container"] *:not(video):not(:has(video)){transition:opacity .15s ease!important}');
  }
  const cur=document.getElementById(ID);
  if(!css){untag();if(cur)cur.remove();return;}
  const el=cur||document.createElement('style');
  el.id=ID;el.textContent=css;
  if(!cur)(document.head||document.documentElement).appendChild(el);
  if(isTT){tagTikTok();if(typeof clearTimeout==='function')clearTimeout(window.__hyunMiniT);if(typeof setTimeout==='function')window.__hyunMiniT=setTimeout(tagTikTok,700);} else untag();
  if(typeof Event==='function'&&typeof dispatchEvent==='function')dispatchEvent(new Event('resize'));
};
const stopDbl=e=>{
  if(e&&e.target&&typeof e.target.closest==='function'&&e.target.closest('#movie_player,video,.html5-video-player')){
    e.preventDefault();e.stopImmediatePropagation();
  }
};
if(window.__hyunMiniDbl){removeEventListener('dblclick',window.__hyunMiniDbl,true);}
window.__hyunMiniDbl=stopDbl;
addEventListener('dblclick',stopDbl,true);
if(window.__hyunMiniFn){
  removeEventListener('yt-navigate-finish',window.__hyunMiniFn);
  removeEventListener('popstate',window.__hyunMiniFn);
  removeEventListener('hashchange',window.__hyunMiniFn);
  removeEventListener('load',window.__hyunMiniFn);
}
window.__hyunMiniFn=apply;
addEventListener('yt-navigate-finish',apply);
addEventListener('popstate',apply);
addEventListener('hashchange',apply);
addEventListener('load',apply);
apply();
}catch{}})()"#;

/// Cleanly removes Work Mini Mode compact CSS, structural tags, and navigation listeners.
const MINI_CSS_OFF_JS: &str = r#"(()=>{try{
if(typeof clearTimeout==='function')clearTimeout(window.__hyunMiniT);delete window.__hyunMiniT;
if(window.__hyunMiniDbl){removeEventListener('dblclick',window.__hyunMiniDbl,true);delete window.__hyunMiniDbl;}
const el=document.getElementById('hyun-mini-style');
if(el)el.remove();
if(document.querySelectorAll){
  for(const n of document.querySelectorAll('[data-hyun-mini-hide]'))n.removeAttribute('data-hyun-mini-hide');
  for(const n of document.querySelectorAll('[data-hyun-mini-full]'))n.removeAttribute('data-hyun-mini-full');
}
if(window.__hyunMiniFn){
  removeEventListener('yt-navigate-finish',window.__hyunMiniFn);
  removeEventListener('popstate',window.__hyunMiniFn);
  removeEventListener('hashchange',window.__hyunMiniFn);
  removeEventListener('load',window.__hyunMiniFn);
  delete window.__hyunMiniFn;
}
if(typeof Event==='function'&&typeof dispatchEvent==='function')dispatchEvent(new Event('resize'));
}catch{}})()"#;

/// Pauses any playing HTML5 video or audio elements when Boss Key hides the browser.
const BOSS_PAUSE_JS: &str = r#"(()=>{try{
for(const m of document.querySelectorAll('video,audio')){
  if(m&&!m.paused&&typeof m.pause==='function')m.pause();
}
}catch{}})()"#;

/// Privacy-preserving, event-driven boolean guard for unsaved edits, uploads, WebRTC/camera/mic calls,
/// and active video playback. Tracks dirty controls per-form so submitting form B never wipes unsaved
/// edits in form A, and preserves draft protection across Back/Forward Cache (`pagehide`/`pageshow`).
/// Never reads or sends text, passwords, form values, or filenames.
const PROTECT_JS: &str = r#"(()=>{const w=window.chrome&&chrome.webview;if(!w)return;const send=w.postMessage.bind(w);
const dirtyEls=new Set(),fileEls=new Set();
let unloadGuard=false,uploads=0,pcs=0,tracks=0,playing=0,last=0,bfHidden=false;
const prune=s=>{for(const el of s)if(el&&el.isConnected===false)s.delete(el);};
const emit=()=>{if(bfHidden)return;prune(dirtyEls);prune(fileEls);const m=((dirtyEls.size>0||unloadGuard)?1:0)|((fileEls.size>0||uploads>0)?2:0)|((pcs>0||tracks>0)?4:0)|(playing>0?8:0);if(m!==last){last=m;try{send({__hyunProtect:m})}catch{}}};
const editable=el=>{if(!el||el.nodeType!==1)return false;const tag=el.tagName;
 if(el.isContentEditable||el.getAttribute('role')==='textbox')return true;
 if(tag==='TEXTAREA'||tag==='SELECT')return true;
 if(tag==='INPUT'){const t=(el.type||'text').toLowerCase();return t!=='button'&&t!=='submit'&&t!=='reset'&&t!=='image'&&t!=='hidden'&&t!=='file'&&t!=='search'&&el.getAttribute('role')!=='searchbox';}
 return false;};
const inForm=(el,f)=>!!f&&(el.form===f||(typeof f.contains==='function'&&f.contains(el)));
const onEdit=e=>{if(!e.isTrusted)return;const el=e.target;if(el&&el.tagName==='INPUT'&&(el.type||'').toLowerCase()==='file'){if(el.files&&el.files.length>0)fileEls.add(el);else fileEls.delete(el);emit();return;}
 if(editable(el)){dirtyEls.add(el);emit();}};
addEventListener('input',onEdit,true);
addEventListener('change',onEdit,true);
const submitTargetsOther=(e,f)=>{const s=e.submitter;const ft=s&&(typeof s.getAttribute==='function'?s.getAttribute('formtarget'):s.formTarget);const t=(ft||(f&&(typeof f.getAttribute==='function'?f.getAttribute('target'):f.target))||'').trim().toLowerCase();return !!t&&t!=='_self';};
addEventListener('submit',e=>{const f=e.target;const d=x=>{if(x===e&&!e.defaultPrevented&&!submitTargetsOther(e,f)){for(const el of [...dirtyEls])if(inForm(el,f))dirtyEls.delete(el);for(const el of [...fileEls])if(inForm(el,f))fileEls.delete(el);emit();}};addEventListener('submit',d);setTimeout(()=>removeEventListener('submit',d));},true);
addEventListener('pagehide',e=>{if(e&&e.persisted){bfHidden=true;if(last!==0){last=0;try{send({__hyunProtect:0})}catch{}}return;}dirtyEls.clear();fileEls.clear();unloadGuard=false;uploads=0;pcs=0;tracks=0;playing=0;emit();});
addEventListener('pageshow',e=>{if(bfHidden||(e&&e.persisted)){bfHidden=false;last=0;emit();}});
const addEv=EventTarget.prototype.addEventListener;
EventTarget.prototype.addEventListener=function(t){if(t==='beforeunload'&&(this===window||this===document)){unloadGuard=true;emit();}return addEv.apply(this,arguments);};
const isUploadBody=b=>b&&(typeof FormData!=='undefined'&&b instanceof FormData||typeof Blob!=='undefined'&&b instanceof Blob);
if(typeof window.fetch==='function'){const F=window.fetch;window.fetch=function(u,o){if(o&&isUploadBody(o.body)){uploads++;emit();return F.apply(this,arguments).finally(()=>{uploads=Math.max(0,uploads-1);emit();});}return F.apply(this,arguments);};}
if(typeof XMLHttpRequest!=='undefined'){const S=XMLHttpRequest.prototype.send;XMLHttpRequest.prototype.send=function(b){if(isUploadBody(b)){uploads++;emit();this.addEventListener('loadend',()=>{uploads=Math.max(0,uploads-1);emit();},{once:true});}return S.apply(this,arguments);};}
if(typeof RTCPeerConnection==='function'){const RPC=RTCPeerConnection;window.RTCPeerConnection=function(...a){const pc=new RPC(...a);let alive=true;pcs++;emit();
 const done=()=>{if(alive){alive=false;pcs=Math.max(0,pcs-1);emit();}};
 const close=pc.close.bind(pc);pc.close=function(){done();return close();};
 pc.addEventListener('connectionstatechange',()=>{if(pc.connectionState==='closed'||pc.connectionState==='failed')done();});
 return pc;};window.RTCPeerConnection.prototype=RPC.prototype;}
const md=navigator.mediaDevices;
if(md){const watchStream=p=>p.then(s=>{if(s&&s.getTracks){for(const tr of s.getTracks()){let live=true;tracks++;emit();const end=()=>{if(live){live=false;tracks=Math.max(0,tracks-1);emit();}};tr.addEventListener('ended',end,{once:true});const st=tr.stop.bind(tr);tr.stop=function(){end();return st();};}}return s;});
 if(typeof md.getUserMedia==='function'){const g=md.getUserMedia.bind(md);md.getUserMedia=function(...a){return watchStream(g(...a));};}
 if(typeof md.getDisplayMedia==='function'){const d=md.getDisplayMedia.bind(md);md.getDisplayMedia=function(...a){return watchStream(d(...a));};}}
const vids=new WeakSet();
const syncVid=(v,on)=>{if(!(v instanceof HTMLVideoElement))return;if(on&&!vids.has(v)){vids.add(v);playing++;emit();}else if(!on&&vids.has(v)){vids.delete(v);playing=Math.max(0,playing-1);emit();}};
addEventListener('playing',e=>syncVid(e.target,true),true);
addEventListener('pause',e=>syncVid(e.target,false),true);
addEventListener('ended',e=>syncVid(e.target,false),true);
addEventListener('emptied',e=>syncVid(e.target,false),true);})()"#;

const BRANDS_JS: &str = r#"(()=>{const d=navigator.userAgentData,P=self.NavigatorUAData&&NavigatorUAData.prototype;
if(!d||!P)return;
const need=l=>l.some(b=>/Edge/.test(b.brand))||!l.some(b=>/Google Chrome/.test(b.brand));
if(!need(d.brands))return;
const g=Object.getOwnPropertyDescriptor(P,'brands'),h=P.getHighEntropyValues,j=P.toJSON,
cv=l=>{const c=l.find(b=>/Chromium/.test(b.brand));return c?c.version:'$MAJOR'},
f=(l,v)=>{let o=l.filter(b=>!/Edge/.test(b.brand));
if(!o.some(b=>/Google Chrome/.test(b.brand)))o=o.concat({brand:'Google Chrome',version:cv(l)});
if(!o.some(b=>/HYUN/.test(b.brand)))o=o.concat({brand:'HYUN',version:v});return o},
w=o=>{if(o.brands)o.brands=f(o.brands,'$MAJOR');if(o.fullVersionList)o.fullVersionList=f(o.fullVersionList,'$FULL');return o};
Object.defineProperty(P,'brands',{...g,get(){return f(g.get.call(this),'$MAJOR')}});
P.getHighEntropyValues=function(x){return h.call(this,x).then(w)};P.toJSON=function(){return w(j.call(this))}})()"#;

/// On the Chrome Web Store, Google shows a "Switch to Chrome" banner, promo popups, and an "Add to Chrome" button
/// to non-Chrome browsers. Madify has its own "Install in Madify" button in the address box, so all of those are
/// hidden to keep the store page clean and the identity Madify's.
const STOREFIX: &str = r#"(()=>{try{
if(!/(^|\.)chromewebstore\.google\.com$/.test(location.hostname))return;
// The "Add to Chrome" button, in any language, opens Madify's installation. Without this the web engine
// shows its own dialog, which says Microsoft Edge.
addEventListener('click',e=>{
  const b=e.target.closest&&e.target.closest('button,[role=button]');
  if(!b||!/chrome/i.test(b.innerText||'')||!/\/detail\//.test(location.pathname)||!window.chrome||!chrome.webview)return;
  e.preventDefault();e.stopImmediatePropagation();chrome.webview.postMessage({__madify_add:true});
},true);
const BAD=['switch to chrome','get chrome','choose chrome','download chrome','install chrome','available on chrome','to add this extension','chuyển sang chrome','tải chrome','cài đặt chrome','beralih ke chrome','unduh chrome','cambiar a chrome','descargar chrome','切换到 chrome','下载 chrome'];
const bad=s=>{s=(s||'').toLowerCase();return BAD.some(b=>s.includes(b))};
const scrub=()=>{
  for(const d of document.querySelectorAll('[role=dialog],[role=alertdialog]')){ if(bad(d.innerText)) d.remove(); }
  for(const el of document.querySelectorAll('a,button,[role=button]')){
    const t=(el.innerText||el.getAttribute('aria-label')||'').trim();
    if(t && t.length<40 && bad(t)) el.style.display='none';
  }
  for(const el of document.querySelectorAll('div[role=alert],section,div')){
    const t=(el.innerText||'').trim();
    if(t && t.length<90 && /^(switch to chrome|chuyển sang chrome|beralih ke chrome|cambiar a chrome|切换到\s*chrome)/i.test(t)) el.style.display='none';
  }
};
const go=()=>{try{scrub()}catch(e){}};
go(); document.addEventListener('DOMContentLoaded',go);
let q=false; const run=()=>{q=false;go()};
new MutationObserver(()=>{if(!q){q=true;requestAnimationFrame(run)}}).observe(document.documentElement,{childList:true,subtree:true});
}catch(e){}})()"#;

/// Windows version number as reported by Chromium browsers.
fn platform_version() -> &'static str {
    let mut v = windows::Win32::System::SystemInformation::OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<windows::Win32::System::SystemInformation::OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    let _ = unsafe { windows::Wdk::System::SystemServices::RtlGetVersion(&mut v) };
    match v.dwBuildNumber {
        26100.. => "19.0.0",
        22621.. => "15.0.0",
        22000.. => "14.0.0",
        _ => "10.0.0",
    }
}

pub const DL_HELD: &str = "Ditahan pemeriksaan keamanan";

pub enum DlEnd {
    Done,
    Paused,
    Stopped(&'static str),
}

pub struct DlRead {
    pub path: std::path::PathBuf,
    pub got: i64,
    pub total: i64,
    pub end: Option<DlEnd>,
}

/// Current state of a download, straight from the engine.
pub fn dl_read(op: &ICoreWebView2DownloadOperation) -> DlRead {
    let (mut got, mut total) = (0, 0);
    let (mut st, mut why) = (COREWEBVIEW2_DOWNLOAD_STATE::default(), COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default());
    unsafe {
        let _ = op.BytesReceived(&mut got);
        let _ = op.TotalBytesToReceive(&mut total);
        // The tab it came from is gone: do not read this as "still running".
        if op.State(&mut st).is_err() {
            st = COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED;
            why = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_SHUTDOWN;
        } else {
            let _ = op.InterruptReason(&mut why);
        }
    }
    let end = match st {
        COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS => None,
        COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED => Some(DlEnd::Done),
        _ => Some(match why {
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED => DlEnd::Paused,
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_SHUTDOWN => DlEnd::Stopped("Dibatalkan"),
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_MALICIOUS
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_BLOCKED_BY_POLICY
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_SECURITY_CHECK_FAILED => DlEnd::Stopped(DL_HELD),
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NO_SPACE => DlEnd::Stopped("Ruang disk tidak cukup"),
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_FAILED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_TIMEOUT
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_DISCONNECTED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_SERVER_DOWN
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_CONTENT_LENGTH_MISMATCH => DlEnd::Stopped("Koneksi terputus"),
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FAILED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_BAD_CONTENT
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FORBIDDEN
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_UNAUTHORIZED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_UNEXPECTED_RESPONSE => DlEnd::Stopped("Server menolak unduhan ini"),
            _ => DlEnd::Stopped("Berkas gagal ditulis"),
        }),
    };
    DlRead { path: read(|p| unsafe { op.ResultFilePath(p) }).into(), got, total, end }
}

pub fn dl_url(op: &ICoreWebView2DownloadOperation) -> String {
    read(|p| unsafe { op.Uri(p) })
}

pub fn dl_can_resume(op: &ICoreWebView2DownloadOperation) -> bool {
    flag(|p| unsafe { op.CanResume(p) })
}

/// The installed WebView2 version.
pub fn version() -> &'static str {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| read(|p| unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), p) }))
}

/// Whether the web engine for this data folder is running, in any window. Its lock file is opened exclusively and
/// disappears by itself when the engine stops.
pub fn running(dir: &Path) -> bool {
    let lock = dir.join("mesin").join("EBWebView").join("lockfile");
    lock.exists() && std::fs::OpenOptions::new().write(true).open(lock).is_err()
}

/// Wait for a process to finish, for at most `ms` milliseconds.
pub fn wait_exit(pid: u32, ms: u32) {
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    if pid == 0 {
        return;
    }
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(h, ms);
            let _ = windows::Win32::Foundation::CloseHandle(h);
        }
    }
}

/// Snapshot of one browser/engine process's memory usage from a single `GetProcessMemoryInfo` call.
#[derive(Clone, Debug)]
pub struct ProcMem {
    pub pid: u32,
    pub name: String,
    pub priv_ws: u64,
    pub commit: u64,
}

fn proc_bytes(pid: u32) -> Option<(u64, u64)> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut m = PROCESS_MEMORY_COUNTERS_EX2::default();
        let n = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
        m.cb = n;
        let ok = GetProcessMemoryInfo(h, &mut m as *mut _ as *mut _, n);
        let _ = CloseHandle(h);
        ok.ok()?;
        Some((m.PrivateWorkingSetSize as u64, m.PrivateUsage as u64))
    }
}

/// Process names, PIDs, Private Working Set, and Private Commit for the HYUN Resource Manager.
pub fn memory_report(env: Option<&Env>) -> Vec<ProcMem> {
    let self_pid = std::process::id();
    let (ws, com) = proc_bytes(self_pid).unwrap_or((0, 0));
    let mut out = vec![ProcMem { pid: self_pid, name: "Aplikasi HYUN (Rust)".to_string(), priv_ws: ws, commit: com }];
    let Some(list) = env
        .and_then(|e| e.cast::<ICoreWebView2Environment8>().ok())
        .and_then(|e| unsafe { e.GetProcessInfos().ok() })
    else {
        return out;
    };
    let mut n = 0;
    let _ = unsafe { list.Count(&mut n) };
    for i in 0..n {
        let Ok(p) = (unsafe { list.GetValueAtIndex(i) }) else { continue };
        let (mut pid, mut kind) = (0, COREWEBVIEW2_PROCESS_KIND::default());
        let _ = unsafe { p.ProcessId(&mut pid) };
        let _ = unsafe { p.Kind(&mut kind) };
        let name = match kind {
            COREWEBVIEW2_PROCESS_KIND_BROWSER => "Mesin web: induk",
            COREWEBVIEW2_PROCESS_KIND_RENDERER => "Mesin web: halaman",
            COREWEBVIEW2_PROCESS_KIND_GPU => "Mesin web: grafis (GPU)",
            COREWEBVIEW2_PROCESS_KIND_UTILITY => "Mesin web: jaringan/audio/penyimpanan",
            _ => "Mesin web: lainnya",
        };
        if let Some((priv_ws, commit)) = proc_bytes(pid as u32) {
            out.push(ProcMem { pid: pid as u32, name: name.to_string(), priv_ws, commit });
        }
    }
    out[1..].sort_by_key(|x| std::cmp::Reverse(x.priv_ws));
    out
}

/// Asynchronously map each WebView2 renderer `FrameId` to its true renderer process PID via
/// `ICoreWebView2Environment13::GetProcessExtendedInfos` (never conflates tabs with `BrowserProcessId`).
pub fn refresh_frame_pids(env: Option<&Env>) {
    let Some(e13) = env.and_then(|e| e.cast::<ICoreWebView2Environment13>().ok()) else { return };
    let done = GetProcessExtendedInfosCompletedHandler::create(Box::new(move |hr, list| {
        if hr.is_err() {
            return Ok(());
        }
        let Some(list) = list else { return Ok(()) };
        let mut map = std::collections::HashMap::new();
        let mut n = 0u32;
        if unsafe { list.Count(&mut n) }.is_ok() {
            for i in 0..n {
                let Ok(ext) = (unsafe { list.GetValueAtIndex(i) }) else { continue };
                let Ok(pi) = (unsafe { ext.ProcessInfo() }) else { continue };
                let (mut pid, mut kind) = (0i32, COREWEBVIEW2_PROCESS_KIND::default());
                let _ = unsafe { pi.ProcessId(&mut pid) };
                let _ = unsafe { pi.Kind(&mut kind) };
                if kind != COREWEBVIEW2_PROCESS_KIND_RENDERER || pid <= 0 {
                    continue;
                }
                let Ok(frames) = (unsafe { ext.AssociatedFrameInfos() }) else { continue };
                let Ok(it) = (unsafe { frames.GetIterator() }) else { continue };
                loop {
                    let mut has = BOOL::default();
                    if unsafe { it.HasCurrent(&mut has) }.is_err() || !has.as_bool() {
                        break;
                    }
                    if let Ok(fi) = unsafe { it.GetCurrent() } {
                        if let Ok(fi2) = fi.cast::<ICoreWebView2FrameInfo2>() {
                            let mut fid = 0u32;
                            if unsafe { fi2.FrameId(&mut fid) }.is_ok() && fid != 0 {
                                map.insert(fid, pid as u32);
                            }
                        }
                    }
                    let mut next = BOOL::default();
                    if unsafe { it.MoveNext(&mut next) }.is_err() || !next.as_bool() {
                        break;
                    }
                }
            }
        }
        post(Ev::FramePids(map));
        Ok(())
    }));
    let _ = unsafe { e13.GetProcessExtendedInfos(&done) };
}
