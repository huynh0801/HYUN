//! The installer's real work: files, shortcuts, and the Windows application list. Everything is per user.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use windows::core::{w, Interface, Result as Win, HSTRING, PCWSTR};
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::{FindResourceW, LoadResource, LockResource, SizeofResource};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Shell::*;

const KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Madify");

/// Madify.exe, stored as an ordinary resource (see build.rs) so that antivirus programs and curious users can
/// find and inspect it.
fn app() -> &'static [u8] {
    unsafe {
        let r = FindResourceW(None, PCWSTR(1 as _), PCWSTR(10 as _)); // RT_RCDATA
        let n = SizeofResource(None, r) as usize;
        match LoadResource(None, r) {
            Ok(g) if n > 0 => std::slice::from_raw_parts(LockResource(g) as *const u8, n),
            _ => &[],
        }
    }
}

/// The application is open, so its files cannot be replaced.
pub const BUSY: &str = "Tutup HYUN dulu, lalu coba lagi";

fn env(name: &str) -> PathBuf {
    std::env::var_os(name).unwrap_or_default().into()
}
pub fn home() -> PathBuf {
    env("LOCALAPPDATA").join("Programs").join("Madify")
}
pub fn data() -> PathBuf {
    env("LOCALAPPDATA").join("Madify")
}
fn links() -> [PathBuf; 2] {
    let desk = unsafe { SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None) }
        .ok()
        .map(|p| unsafe {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as _));
            PathBuf::from(s)
        })
        .unwrap_or_default();
    [desk.join("HYUN.lnk"), env("APPDATA").join("Microsoft\\Windows\\Start Menu\\Programs\\HYUN.lnk")]
}

/// WebView2 Runtime is installed for all users or for this user.
pub fn has_webview() -> bool {
    let id = "Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
    [(HKEY_LOCAL_MACHINE, "SOFTWARE\\WOW6432Node\\"), (HKEY_LOCAL_MACHINE, "SOFTWARE\\"), (HKEY_CURRENT_USER, "Software\\")].iter().any(|(root, pre)| {
        let (mut b, mut n) = ([0u16; 64], 128u32);
        let k = HSTRING::from(format!("{pre}{id}"));
        let r = unsafe { RegGetValueW(*root, &k, w!("pv"), RRF_RT_REG_SZ, None, Some(b.as_mut_ptr() as _), Some(&mut n)) };
        let v = String::from_utf16_lossy(&b[..(n as usize / 2).saturating_sub(1).min(64)]);
        r.is_ok() && !v.is_empty() && v != "0.0.0.0"
    })
}

/// An installed HYUN/Madify: its exe, version, and whether it is already on the HYUN 1.0+ version epoch.
pub fn installed() -> Option<(PathBuf, String, bool)> {
    let exe = home().join("Madify.exe");
    if !exe.exists() {
        return None;
    }
    let (mut b, mut n) = ([0u16; 64], 128u32);
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, KEY, w!("DisplayVersion"), RRF_RT_REG_SZ, None, Some(b.as_mut_ptr() as _), Some(&mut n)) };
    let v = if r.is_ok() { String::from_utf16_lossy(&b[..(n as usize / 2).saturating_sub(1).min(64)]) } else { String::new() };
    let (mut epoch, mut en) = (0u32, 4u32);
    let er = unsafe { RegGetValueW(HKEY_CURRENT_USER, KEY, w!("HyunEpoch"), RRF_RT_REG_DWORD, None, Some(&mut epoch as *mut u32 as _), Some(&mut en)) };
    let has_epoch = er.is_ok() && epoch >= 1;
    Some((exe, v, has_epoch))
}

/// Compare an installed version against this installer's version.
/// Performs a one-time migration from legacy pre-1.0 Madify/HYUN Preview builds (`1.2.x` without `HyunEpoch`)
/// so users upgrading from `1.2.3` to `1.0.0-rc.1` get a direct in-place upgrade, while still preventing
/// downgrades once on the HYUN 1.0+ epoch.
pub fn compare_installed(installed_ver: &str, has_hyun_epoch: bool, installer_ver: &str) -> std::cmp::Ordering {
    let inst = order(installed_ver);
    let next = order(installer_ver);
    if !has_hyun_epoch && inst.0[0] == 1 && inst.0[1] == 2 {
        return std::cmp::Ordering::Less;
    }
    inst.cmp(&next)
}

/// Version order for comparison. Final releases rank above prereleases (`1.0.0 > 1.0.0-rc1`).
pub fn order(v: &str) -> ([u32; 3], bool, u32) {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let mut n = [0; 3];
    for (o, p) in n.iter_mut().zip(core.split('.')) {
        *o = p.parse().unwrap_or(0);
    }
    let (is_final, pre_num) = match pre {
        None => (true, 0),
        Some(p) => {
            let digits: String = p.chars().filter(|c| c.is_ascii_digit()).collect();
            (false, digits.parse().unwrap_or(0))
        }
    };
    (n, is_final, pre_num)
}

fn link(at: &Path, exe: &Path) -> Win<()> {
    unsafe {
        let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        l.SetPath(&HSTRING::from(exe))?;
        l.SetWorkingDirectory(&HSTRING::from(exe.parent().unwrap_or(exe)))?;
        l.SetDescription(w!("HYUN Browser"))?;
        l.cast::<IPersistFile>()?.Save(&HSTRING::from(at), true)
    }
}

fn set(name: PCWSTR, v: &str) {
    let v: Vec<u16> = v.encode_utf16().chain([0]).collect();
    let _ = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, KEY, name, REG_SZ.0, Some(v.as_ptr() as _), v.len() as u32 * 2) };
}
fn set_num(name: PCWSTR, v: u32) {
    let _ = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, KEY, name, REG_DWORD.0, Some(&v as *const u32 as _), 4) };
}

/// Wait until the exe is no longer in use. A file that does not exist counts as free.
fn free(exe: &Path, wait: Duration) -> bool {
    let end = Instant::now() + wait;
    loop {
        if !exe.exists() || std::fs::OpenOptions::new().write(true).open(exe).is_ok() {
            return true;
        }
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Verify embedded RCDATA payload against compile-time SHA-256 before writing anything to disk.
pub fn verify_embedded() -> Result<(usize, String), String> {
    let bytes = app();
    if bytes.is_empty() {
        return Err("Embedded Madify.exe payload is missing".into());
    }
    let got = crate::sha256::hex(bytes);
    let expected = env!("HYUN_APP_SHA256");
    if !got.eq_ignore_ascii_case(expected) {
        return Err(format!("Installer integrity mismatch (expected {expected}, got {got})"));
    }
    Ok((bytes.len(), got))
}

/// Write payload bytes to `.new`, verify on-disk SHA-256, and atomically rename into `exe`.
fn put_verified(exe: &Path, bytes: &[u8], expected_sha: &str) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("Madify.exe".into());
    }
    if !crate::sha256::hex(bytes).eq_ignore_ascii_case(expected_sha) {
        return Err("SHA-256 payload mismatch".into());
    }
    let new = exe.with_extension("new");
    if let Err(e) = std::fs::write(&new, bytes) {
        let _ = std::fs::remove_file(&new);
        return Err(e.to_string());
    }
    let written = std::fs::read(&new).map_err(|e| {
        let _ = std::fs::remove_file(&new);
        e.to_string()
    })?;
    if !crate::sha256::hex(&written).eq_ignore_ascii_case(expected_sha) {
        let _ = std::fs::remove_file(&new);
        return Err("SHA-256 disk verify failed".into());
    }
    if let Err(e) = std::fs::rename(&new, exe) {
        let _ = std::fs::remove_file(&new);
        return Err(e.to_string());
    }
    Ok(())
}

/// Write next to it first and then swap, so that the old exe stays intact when the disk is full.
fn put(exe: &Path) -> Result<(), String> {
    let (_, sha) = verify_embedded()?;
    put_verified(exe, app(), &sha)
}

pub fn install(desktop: bool, start: bool, lang: usize, step: impl Fn(f32)) -> Result<PathBuf, String> {
    let dir = home();
    let exe = dir.join("Madify.exe");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    if !free(&exe, Duration::from_millis(1500)) {
        return Err(BUSY.into());
    }
    step(0.2);
    put(&exe)?;
    std::fs::write(dir.join("HYUN-LICENSE.txt"), include_bytes!("../../LICENSE")).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("HYUN-THIRD-PARTY.md"), include_bytes!("../../THIRD-PARTY.md")).map_err(|e| e.to_string())?;
    step(0.6);
    let un = dir.join("Uninstall.exe");
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    if me != un {
        std::fs::copy(&me, &un).map_err(|e| e.to_string())?;
    }
    step(0.75);
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    for (at, on) in links().iter().zip([desktop, start]) {
        if on {
            link(at, &exe).map_err(|e| e.to_string())?;
        }
    }
    step(0.9);
    let q = |p: &Path| format!("\"{}\"", p.display());
    set(w!("DisplayName"), "HYUN");
    set(w!("DisplayVersion"), env!("CARGO_PKG_VERSION"));
    set_num(w!("HyunEpoch"), 1);
    set(w!("Publisher"), "HYUN");
    set(w!("DisplayIcon"), &q(&exe));
    set(w!("InstallLocation"), &dir.display().to_string());
    set(w!("UninstallString"), &format!("{} --uninstall", q(&un)));
    set(w!("QuietUninstallString"), &format!("{} --uninstall --silent", q(&un)));
    set_num(w!("NoModify"), 1);
    set_num(w!("NoRepair"), 1);
    set_num(w!("EstimatedSize"), ((app().len() + std::fs::metadata(&un).map_or(0, |m| m.len() as usize)) / 1024) as u32);
    // The language chosen in the installer is used by Madify when it first opens.
    let cfg = data().join("pengaturan.json");
    if !cfg.exists() {
        let _ = std::fs::create_dir_all(data()).and_then(|_| std::fs::write(&cfg, format!("{{\"lang\":{lang}}}")));
    }
    step(1.0);
    Ok(exe)
}

/// Replace the exe that called for the update after it has closed. Shortcuts and data are not touched.
pub fn update(exe: &Path, step: impl Fn(f32)) -> Result<PathBuf, String> {
    if !exe.file_name().is_some_and(|n| n.eq_ignore_ascii_case("madify.exe")) || !exe.exists() {
        return Err(exe.display().to_string());
    }
    if !free(exe, Duration::from_secs(20)) {
        return Err(BUSY.into());
    }
    step(0.4);
    put(exe)?;
    step(0.8);
    if exe == home().join("Madify.exe") {
        let _ = std::env::current_exe().and_then(|me| std::fs::copy(me, home().join("Uninstall.exe")));
        set(w!("DisplayVersion"), env!("CARGO_PKG_VERSION"));
        set_num(w!("HyunEpoch"), 1);
    }
    step(1.0);
    Ok(exe.into())
}

/// Only Madify's own files are deleted; the installation folder is removed when it is empty.
pub fn uninstall(with_data: bool, step: impl Fn(f32)) -> Result<PathBuf, String> {
    let dir = home();
    let exe = dir.join("Madify.exe");
    if !free(&exe, Duration::from_millis(1500)) {
        return Err(BUSY.into());
    }
    let gone = |p: &Path| match std::fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
        _ => Ok(()),
    };
    gone(&exe)?;
    gone(&dir.join("HYUN-LICENSE.txt"))?;
    gone(&dir.join("HYUN-THIRD-PARTY.md"))?;
    step(0.3);
    let un = dir.join("Uninstall.exe");
    if std::env::current_exe().is_ok_and(|me| me == un) {
        // Silent mode runs directly from here. A running exe cannot be deleted, but it can be moved.
        // The temporary folder may be on another drive, where moving is impossible: then it goes next door.
        let name = format!("{ASIDE}{}.exe", std::process::id());
        std::fs::rename(&un, std::env::temp_dir().join(&name)).or_else(|_| std::fs::rename(&un, dir.with_file_name(&name))).map_err(|e| e.to_string())?;
    } else {
        // The original Uninstall.exe has just closed itself; give it a moment.
        free(&un, Duration::from_secs(5));
        gone(&un)?;
    }
    let _ = std::fs::remove_dir(&dir);
    step(0.5);
    for l in links() {
        gone(&l)?;
    }
    let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, KEY) };
    // The browser registration Madify creates when the user makes it the default.
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, w!("Software\\Classes\\MadifyHTML"));
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, w!("Software\\Classes\\AppUserModelId\\Madriztra.Madify"));
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, w!("Software\\Clients\\StartMenuInternet\\Madify"));
        let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, w!("Software\\RegisteredApplications"), w!("Madify"));
    }
    step(0.7);
    if with_data && data().exists() {
        std::fs::remove_dir_all(data()).map_err(|e| e.to_string())?;
    }
    step(1.0);
    Ok(dir)
}

/// An exe cannot delete itself, so uninstalling runs from a copy in the temporary folder.
pub fn move_to_temp() -> bool {
    let Ok(me) = std::env::current_exe() else { return false };
    if me.parent() != Some(home().as_path()) {
        return false;
    }
    let copy = std::env::temp_dir().join(format!("{ASIDE}{}.exe", std::process::id()));
    std::fs::copy(&me, &copy).is_ok() && Command::new(&copy).arg("--uninstall").spawn().is_ok()
}

/// Name of an uninstaller that was moved or copied out of the installation folder.
const ASIDE: &str = "madify-uninstall-";

/// Delete uninstallers left behind by an earlier run. A running program cannot delete itself, and starting a
/// hidden command prompt to do it afterwards is what malware does, so the file simply waits in the temporary
/// folder. The one that is running is still in use and stays.
pub fn tidy() {
    for dir in [Some(std::env::temp_dir()), home().parent().map(PathBuf::from)].into_iter().flatten() {
        for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let id = name.strip_prefix(ASIDE).and_then(|n| n.strip_suffix(".exe"));
            if id.is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())) {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_order_handles_semver_and_rc() {
        assert!(order("1.2.4") > order("1.2.3"));
        assert!(order("1.0.0") > order("1.0.0-rc2"));
        assert!(order("1.0.0-rc2") > order("1.0.0-rc1"));
        assert_eq!(order("v1.2.3"), order("1.2.3"));
    }

    #[test]
    fn legacy_1_2_3_upgrades_once_to_hyun_1_0_rc1_without_allowing_future_downgrade() {
        use std::cmp::Ordering::*;
        // Installed legacy Preview/Madify 1.2.3 (no HyunEpoch) upgrades cleanly to 1.0.0-rc.1
        assert_eq!(compare_installed("1.2.3", false, "1.0.0-rc.1"), Less);
        // Once on HyunEpoch >= 1, standard SemVer ordering applies strictly (no silent downgrade)
        assert_eq!(compare_installed("1.2.3", true, "1.0.0-rc.1"), Greater);
        assert_eq!(compare_installed("1.0.0-rc.1", true, "1.0.0-rc.2"), Less);
        assert_eq!(compare_installed("1.0.0-rc.1", true, "1.0.0"), Less);
        assert_eq!(compare_installed("1.0.0", true, "1.0.0-rc.1"), Greater);
        assert_eq!(compare_installed("1.0.0-rc.1", true, "1.0.0-rc.1"), Equal);
    }

    #[test]
    fn put_verified_swaps_atomically_and_rejects_mismatch() {
        let dir = std::env::temp_dir().join(format!("hyun-setup-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("Madify.exe");
        let payload = b"HYUN-TEST-BINARY-PAYLOAD";
        let sha = crate::sha256::hex(payload);

        // Matching SHA-256 commits atomically and leaves no .new file
        put_verified(&exe, payload, &sha).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), payload);
        assert!(!exe.with_extension("new").exists());

        // Wrong SHA-256 MUST fail and leave the original exe intact
        let bad = put_verified(&exe, b"TAMPERED", &sha);
        assert!(bad.is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), payload);
        assert!(!exe.with_extension("new").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
