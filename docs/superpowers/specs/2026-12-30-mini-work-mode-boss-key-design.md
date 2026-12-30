# HYUN Mini Work Mode & Global Boss Key — Design Spec

Date: 2026-12-30  
Branch: `personal/dev`

## 1. Goal
Add a zero-overhead **Mini Work Mode** (`Chế độ xem nhỏ`) and global **Boss Key** (`Ẩn nhanh`) so users can watch YouTube/TikTok in a super-compact, freely resizable, Always-on-Top window while working in other apps, and instantly hide HYUN (including Taskbar entry + immediate mute & video pause) with a customizable global shortcut when someone approaches.

## 2. Components & Architecture

### 2.1 Keyboard Shortcuts & Global Hotkey (`src/keys.rs`, `src/main.rs`, `src/app.rs`)
- Add two commands to `app::Cmd`:
  - `Cmd::MiniMode` — default `Alt+M` (`id: "mini-mode"`, label: `"Mode mini kerja"` / VN: `"Chế độ xem nhỏ"`).
  - `Cmd::BossKey` — default `Alt+Shift+H` (`id: "boss-key"`, label: `"Sembunyikan cepat"` / VN: `"Ẩn nhanh (Boss Key)"`).
- Both appear automatically in **Settings → Shortcuts (`KEYS`)**, reuse HYUN's existing conflict-checked shortcut picker, and persist in `Settings::keys` (100% backward-compatible with older profiles).
- Add `keys::to_hotkey(chord: u32) -> Option<(u32, u32)>` converting a chord to Win32 `(MOD_* | MOD_NOREPEAT, vk)` for `RegisterHotKey(hwnd, BOSS_HOTKEY_ID, mods, vk)`.
- In `src/main.rs`:
  - Expose `pub fn sync_boss_hotkey(hwnd: HWND, chord: u32) -> bool` (calls `UnregisterHotKey` then `RegisterHotKey`; returns `false` if another app owns that hotkey so Settings displays a clear warning modal instead of silently failing).
  - Handle `WM_HOTKEY` (`wp.0 == BOSS_HOTKEY_ID`) → dispatch `Ev::BossToggle`.
  - Call `UnregisterHotKey` cleanly on `WM_DESTROY`.
  - In `WM_GETMINMAXINFO`: check `app::is_mini_mode()` → allow `220×160` (DPI-scaled) in Mini Mode vs `480×360` in normal mode.
  - In `WM_NCHITTEST`: keep standard window resize edges (`HTLEFT`/`HTRIGHT`/`HTTOP`/`HTBOTTOM`/corners) and allow dragging on the 28px mini bar (`HTCAPTION` outside buttons/edit).

### 2.2 Mini Work Mode (`src/app.rs`, `src/ui.rs`, `src/store.rs`)
- Persist optional `mini_place: Option<Place>` (last Mini Mode `(left, top, right, bottom, false)`) and `mini_alpha: u8` (`255`, `217` (~85%), `166` (~65%); default `255`) in `Settings` (with `#[serde(default)]` for legacy profiles).
- Entering Mini Mode (`toggle_mini()`):
  - Exit fullscreen if active; snapshot normal `WINDOWPLACEMENT` + window style (`self.mini_saved`).
  - Compute target rect from `self.set.mini_place` (validated on visible monitor work area) or default bottom-right `360×240` (DPI-scaled).
  - Apply `SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_SHOWWINDOW)` and `apply_mini_opacity()`.
  - Apply `MINI_CSS` to active WebView (and any subsequent navigations while `mini_mode == true`).
- Exiting Mini Mode:
  - Save current window rect to `self.set.mini_place` & `save_settings()`.
  - Remove `HWND_TOPMOST` (`HWND_NOTOPMOST`), restore full `255` opacity (clear `WS_EX_LAYERED` when `255` so DWM compositor stays fast), restore saved normal `WINDOWPLACEMENT`, and remove `MINI_CSS` from views.
- Compact `28 px` (DPI-scaled) Mini Chrome (`src/ui.rs`):
  - Hides tab strip, bookmark bar, vertical sidebar, update notice, and extra toolbar icons.
  - Renders a clean `28 px` bar with drag area + Back (`←`), Reload (`↻`), Compact Address Toggle (`🔍` / `Ctrl+L` expands `self.edit` inline in the 28px bar; `Enter`/`Esc` collapses it), Opacity Cycle (`100% → 85% → 65%`), Exit Mini Mode (`⤢`), Close (`✕`).
  - Also accessible directly from the Main Menu and toolbar (toggleable button).

### 2.3 Site-Specific Compact Video CSS (`src/engine.rs`)
- Event-driven `MINI_CSS_JS` injected via `AddScriptToExecuteOnDocumentCreated` (swapped in when Mini Mode turns ON and removed when OFF) + immediate `ExecuteScript` on the active view so toggling Mini Mode takes effect instantaneously without reloading the video!
- Targets strictly YouTube (`/watch`, `/shorts`) and TikTok (`tiktok.com`):
  - **YouTube**: hides `#masthead-container`, `#secondary`, `#below`, `ytd-mini-guide-renderer`, `tp-yt-app-drawer`; makes `#movie_player` / `.html5-video-player` / Shorts player fill `100vw × 100vh` (`position: fixed; inset: 0; z-index: 9999`) while keeping all native player controls (play/pause, seek bar, volume, captions, Shorts scroll).
  - **TikTok**: hides fixed top header (`[data-e2e="top-bar"]`, `header`), left nav sidebar (`[data-e2e="nav-side-bar"]`, `[class*="DivSideNavContainer"]`), and right comments panel when viewport width `< 520px`, expanding the video feed cleanly for vertical scrolling (`wheel` / `ArrowUp` / `ArrowDown`).
- Removes its `<style id="hyun-mini-style">` immediately upon exiting Mini Mode.

### 2.4 Global Boss Key (`src/app.rs`, `src/engine.rs`)
- State: `boss_hidden: bool`, `boss_muted_tabs: Vec<u64>` (only tab IDs that were NOT previously muted by the user).
- Triggered via `Ev::BossToggle` (from `WM_HOTKEY` anywhere on Windows or `Cmd::BossKey` in-window):
  - **Hide (`!self.boss_hidden`):**
    1. For every tab with a live `View` whose `t.muted == false`: call `v.mute(true)` and record `t.id` in `self.boss_muted_tabs`.
    2. Execute `BOSS_PAUSE_JS` (`document.querySelectorAll('video,audio').forEach(m=>{if(!m.paused)m.pause()})`) on the active view (and any audible view).
    3. Call `ShowWindow(self.hwnd, SW_HIDE)` — completely removes the window from both screen and Taskbar.
    4. Set `self.boss_hidden = true`.
  - **Restore (`self.boss_hidden`):**
    1. Call `ShowWindow(self.hwnd, if self.mini_mode { SW_SHOWNA } else { SW_SHOW })`, re-assert `HWND_TOPMOST` if `self.mini_mode`, else `SetForegroundWindow(self.hwnd)`.
    2. For every tab ID in `std::mem::take(&mut self.boss_muted_tabs)`: restore `v.mute(false)` (only if user didn't explicitly mute it; video stays safely paused until user clicks Play).
    3. Set `self.boss_hidden = false`.

## 3. Verification Plan
- Rust unit tests: `keys::to_hotkey`, `Cmd::MiniMode` & `Cmd::BossKey` shortcut collision & persistence, `Settings` legacy JSON backward-compatibility (`mini_place`, `mini_alpha`), opacity cycling & chrome height in Mini Mode.
- Node.js tests (`tools/mini-mode.test.cjs`): verify `MINI_CSS_JS` activates on YouTube/TikTok, cleans up cleanly on exit, skips unrelated sites, and `BOSS_PAUSE_JS` pauses playing video/audio cleanly.
- Live Windows verification script: launch release binary, enter Mini Mode, confirm `WS_EX_TOPMOST` + window shrinks to `240×400` (< 480×360), confirm opacity change (`WS_EX_LAYERED`), confirm Boss Key hide/restore, and confirm clean exit with 0 orphan processes.
