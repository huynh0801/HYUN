//! The ad blocker package: filter lists turned into an extension that the web engine runs by itself, made by
//! `tools/filters.py`. Requests are matched inside the engine. Only the files below are read here, when a page opens.
use crate::store::host_of;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const PACK: &[u8] = include_bytes!("../assets/blocker.zip");
/// Follows from the `key` in the package's manifest.
pub const ID: &str = "kmdkaccepiamihbeachklbeneiiehebj";

static HOME: OnceLock<PathBuf> = OnceLock::new();

const IMMUTABLE_FILTER_FILES: &[&str] = &[
    "ads.json",
    "hide.css",
    "sites.txt",
    "hosts.txt",
    "popups.txt",
    "LICENSE.txt",
    "base-manifest.json",
];

fn unpack_zip_to(dest: &Path, stamp: &str) -> Option<()> {
    let _ = std::fs::remove_dir_all(dest);
    std::fs::create_dir_all(dest).ok()?;
    let zip = dest.join("paket.zip");
    std::fs::write(&zip, PACK).ok()?;
    let tar = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into())).join("System32\\tar.exe");
    let run = std::process::Command::new(tar).arg("-xf").arg(&zip).arg("-C").arg(dest).creation_flags(0x0800_0000).status().ok()?;
    let _ = std::fs::remove_file(&zip);
    if !run.success() {
        return None;
    }
    std::fs::copy(dest.join("manifest.json"), dest.join("base-manifest.json")).ok()?;
    std::fs::write(dest.join("cap"), stamp).ok()?;
    Some(())
}

/// Shared version-stamped read-only filter cache so fresh profiles skip spawning `tar.exe`.
fn shared_filter_cache(stamp: &str) -> Option<PathBuf> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    let cache = local.join("Madify").join("cache").join(format!("pemblokir-{stamp}"));
    if std::fs::read_to_string(cache.join("cap")).ok().as_deref() == Some(stamp)
        && IMMUTABLE_FILTER_FILES.iter().all(|f| cache.join(f).is_file())
    {
        return Some(cache);
    }
    let tmp = local.join("Madify").join("cache").join(format!("pemblokir-{stamp}.tmp-{}", std::process::id()));
    unpack_zip_to(&tmp, stamp)?;
    if cache.exists() {
        let _ = std::fs::remove_dir_all(&tmp);
    } else if std::fs::rename(&tmp, &cache).is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
        if std::fs::read_to_string(cache.join("cap")).ok().as_deref() != Some(stamp) {
            return None;
        }
    }
    Some(cache)
}

fn link_or_copy_from_cache(cache: &Path, dest: &Path, stamp: &str) -> Option<()> {
    let _ = std::fs::remove_dir_all(dest);
    std::fs::create_dir_all(dest).ok()?;
    for name in IMMUTABLE_FILTER_FILES {
        let src = cache.join(name);
        let dst = dest.join(name);
        if std::fs::hard_link(&src, &dst).is_err() {
            std::fs::copy(&src, &dst).ok()?;
        }
    }
    // Always copy mutable manifest so per-site shield updates never touch the shared cache.
    std::fs::copy(cache.join("base-manifest.json"), dest.join("manifest.json")).ok()?;
    std::fs::write(dest.join("exceptions.json"), b"[]").ok()?;
    std::fs::write(dest.join("cap"), stamp).ok()?;
    Some(())
}

/// Unpack the full ad blocker package next to the other data.
/// P0 safety invariant: always provides the complete EasyList + EasyPrivacy ruleset
/// before the very first page navigation — never leaves an unprotected first-page gap.
pub fn prepare(dir: &Path, sites: &crate::shield::Sites, private: bool) -> Option<bool> {
    let (home, new) = (dir.join("pemblokir"), dir.join("pemblokir.baru"));
    let stamp = env!("HYUN_FILTER_STAMP");
    let fresh = std::fs::read_to_string(home.join("cap")).ok().as_deref() != Some(stamp);
    if fresh {
        let seeded = shared_filter_cache(stamp)
            .and_then(|cache| link_or_copy_from_cache(&cache, &new, stamp));
        if seeded.is_none() {
            unpack_zip_to(&new, stamp)?;
        }
        crate::shield::configure(&new, sites)?;
        if home.exists() {
            std::fs::remove_dir_all(&home).ok()?;
        }
        std::fs::rename(&new, &home).ok()?;
    }
    let changed = !fresh && !private && crate::shield::configure(&home, sites)?;
    let _ = HOME.set(home);
    Some(fresh || changed)
}

pub fn home() -> Option<&'static PathBuf> {
    HOME.get()
}

// The embedded lists are fixed for the lifetime of the process. Do not cache a
// missing file: preparation may not have finished yet.
fn rules(cache: &'static OnceLock<String>, name: &str) -> &'static str {
    if let Some(s) = cache.get() {
        return s;
    }
    let Some(text) = HOME.get().and_then(|h| std::fs::read_to_string(h.join(name)).ok()) else { return "" };
    cache.get_or_init(|| text)
}

static HOSTS: OnceLock<String> = OnceLock::new();
static POPUPS: OnceLock<String> = OnceLock::new();
static SITES: OnceLock<String> = OnceLock::new();

/// The host itself and the domains above it: `a.b.com`, `b.com`.
fn parents(host: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(host), |h| h.split_once('.').map(|x| x.1)).filter(|h| h.contains('.'))
}

/// The last two labels. Close enough to tell one site from another here.
pub fn base(host: &str) -> &str {
    host.rmatch_indices('.').nth(1).map_or(host, |(i, _)| &host[i + 1..])
}

/// The line whose first field is `key`, in a text sorted by that field.
fn line<'a>(list: &'a str, key: &str) -> Option<&'a str> {
    let b = list.as_bytes();
    let (mut lo, mut hi) = (0, b.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        let from = b[lo..mid].iter().rposition(|c| *c == b'\n').map_or(lo, |i| lo + i + 1);
        let to = b[mid..hi].iter().position(|c| *c == b'\n').map_or(hi, |i| mid + i);
        let l = &list[from..to];
        match l.split('\t').next().unwrap_or("").cmp(key) {
            std::cmp::Ordering::Equal => return Some(l),
            std::cmp::Ordering::Less => lo = to + 1,
            std::cmp::Ordering::Greater => hi = from,
        }
    }
    None
}

fn listed(list: &str, host: &str) -> bool {
    parents(host).any(|h| line(list, h).is_some())
}

/// For private windows, where the engine runs no extensions: a request from `page` to an ad host of another site.
pub fn is_ad_request(url: &str, page: &str) -> bool {
    let (to, from) = (host_of(url).to_ascii_lowercase(), host_of(page));
    base(&to) != base(from) && listed(rules(&HOSTS, "hosts.txt"), &to)
}

// Match destination labels only. Query strings and ordinary mentions are irrelevant.
pub fn bet_popup(url: &str, page: &str) -> bool {
    let to = host_of(url).to_ascii_lowercase();
    let from = host_of(page).to_ascii_lowercase();
    if from.is_empty() || base(&to) == base(&from) { return false; }
    to.split('.').any(|label| {
        ["fabet","lucky88","vj88","vu88","fun88","kubet","fb88","jun88","shbet","789bet","8xbet","okvip","1xbet"]
            .iter().any(|brand| label.strip_prefix(brand).is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit())))
    })
}

/// `url`, opened from `page`, is an ad. `asked`: it follows a click, so only pop-up hosts count.
pub fn is_ad_page(url: &str, page: &str, asked: bool) -> bool {
    let (to, from) = (host_of(url).to_ascii_lowercase(), host_of(page));
    if to.is_empty() || from.is_empty() || base(&to) == base(from) {
        return false;
    }
    let list = if asked { rules(&POPUPS, "popups.txt") } else { rules(&HOSTS, "hosts.txt") };
    listed(list, &to)
}

/// Decide whether a user-initiated `NewWindowRequested` navigation should be blocked by the shield.
/// Blocks empty/`about:blank` popunder staging tabs (unless a sized OAuth/dialog window), known popup
/// networks (`popups.txt`), full ad/tracker hosts (`hosts.txt` + `store::BLOCKED`), and betting popups.
pub fn should_block_new_window(to: &str, from: &str, has_size: bool) -> bool {
    let trimmed = to.trim();
    if !has_size && (trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank")) {
        return true;
    }
    if is_ad_page(trimmed, from, true) || is_ad_request(trimmed, from) || bet_popup(trimmed, from) {
        return true;
    }
    let (h_to, h_from) = (host_of(trimmed).to_ascii_lowercase(), host_of(from).to_ascii_lowercase());
    !h_to.is_empty() && !h_from.is_empty() && base(&h_to) != base(&h_from) && crate::store::is_blocked(trimmed)
}

/// How many of these hosts, asked for by `page`, are ad hosts.
pub fn count_ads(hosts: &[&str], page: &str) -> u64 {
    let (list, from) = (rules(&HOSTS, "hosts.txt"), base(host_of(page)));
    hosts.iter().filter(|h| base(h) != from && listed(list, h)).count() as u64
}

/// Script that hides the ads of one site, for its pages only.
pub fn hide_script(url: &str) -> Option<String> {
    let host = host_of(url).to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    css_script(rules(&SITES, "sites.txt"), &host)
}

fn css_script(list: &str, host: &str) -> Option<String> {
    let mut css: Vec<String> = Vec::new();
    for h in parents(host) {
        let Some(l) = line(list, h) else { continue };
        let mut part = l.split('\t').skip(1).map(|p| p.split('§').filter(|s| !s.is_empty()));
        let (hide, show) = (part.next()?, part.next()?);
        css.extend(hide.map(|s| format!("{s}{{display:none!important}}")));
        css.extend(show.map(|s| format!("{s}{{display:revert!important}}")));
    }
    if css.is_empty() {
        return None;
    }
    let css = serde_json::to_string(&css).ok()?;
    Some(format!(
        "(()=>{{try{{const s=new CSSStyleSheet();for(const r of {css})try{{s.insertRule(r,s.cssRules.length)}}catch(e){{}}document.adoptedStyleSheets=[...document.adoptedStyleSheets,s]}}catch(e){{}}}})()"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_parents() {
        let list = "ads.com\nb.net\nz.org\n";
        assert!(listed(list, "ads.com") && listed(list, "x.y.ads.com") && listed(list, "z.org"));
        for n in 1..60 {
            let all: String = (0..n).map(|i| format!("h{i:03}.com\n")).collect();
            assert!((0..n).all(|i| listed(&all, &format!("h{i:03}.com"))) && !listed(&all, "a.com") && !listed(&all, "h0005.com") && !listed(&all, "z.com"));
        }
        assert!(!listed(list, "myads.com") && !listed(list, "com") && !listed(list, "net"));
        assert_eq!((base("a.b.c.com"), base("c.com"), base("localhost")), ("c.com", "c.com", "localhost"));
    }

    #[test]
    fn betting_popups_are_cross_site_and_label_scoped() {
        let site = "https://blog.example/";
        assert!(bet_popup("https://go.fabet88.example/p", site));
        assert!(!bet_popup("https://normal.example/?ad=jun88", site));
        assert!(!bet_popup("https://notfabet.example", site));
        assert!(!bet_popup("https://go.fabet.example/", "https://fabet.example/"));
    }

    #[test]
    fn new_window_blocker_stops_popunders_and_keeps_legit_links() {
        let site = "https://stream.example/watch";
        // Blank popunder staging tab without dialog size -> blocked; sized OAuth dialog -> allowed
        assert!(should_block_new_window("about:blank", site, false));
        assert!(should_block_new_window("", site, false));
        assert!(!should_block_new_window("about:blank", site, true));
        // Known popunder/ad networks in BLOCKED / hosts.txt / bet_popup -> blocked
        assert!(should_block_new_window("https://trk.adsterra.com/go", site, false));
        assert!(should_block_new_window("https://go.popads.net/x", site, false));
        assert!(should_block_new_window("https://ad.doubleclick.net/clk", site, false));
        assert!(should_block_new_window("https://go.jun88.example/", site, false));
        // Legitimate cross-site links and sign-in pages -> allowed
        assert!(!should_block_new_window("https://github.com/huynh0801/HYUN", site, false));
        assert!(!should_block_new_window("https://accounts.google.com/o/oauth2/auth", site, true));
        assert!(!should_block_new_window("https://stream.example/next", site, false));
    }

    #[test]
    fn site_rules() {
        let list = "a.com\t.x§#y\t\nb.a.com\t\t.x\n";
        let s = css_script(list, "b.a.com").unwrap();
        assert!(s.contains(".x{display:revert!important}") && s.contains("#y{display:none!important}"));
        assert!(css_script(list, "c.com").is_none());
    }

    #[test]
    fn package_unpacks() {
        let dir = std::env::temp_dir().join(format!("madify-blocker-{}", std::process::id()));
        let empty = crate::shield::Sites::new();
        assert_eq!(prepare(&dir, &empty, false), Some(true));
        let manifest = dir.join("pemblokir/manifest.json");
        let first_man = std::fs::read_to_string(&manifest).unwrap();
        assert!(first_man.contains("\"ads.json\"") && !first_man.contains("ads-core.json"));
        assert!(!dir.join("pemblokir/staged").exists());
        assert_eq!(prepare(&dir, &empty, false), Some(false));
        let sites = crate::shield::Sites::from([("reader.test".into(), crate::shield::Mode::Popups)]);
        assert_eq!(prepare(&dir, &sites, false), Some(true));
        assert_eq!(prepare(&dir, &sites, false), Some(false));
        assert!(std::fs::read_to_string(&manifest).unwrap().contains("*://reader.test/*"));
        assert_eq!(prepare(&dir, &empty, false), Some(true));
        assert!(!std::fs::read_to_string(&manifest).unwrap().contains("reader.test"));
        assert!(is_ad_page("https://x.doubleclick.net/a", "https://news.com/", false));
        assert!(!is_ad_page("https://news.com/", "https://www.news.com/", false));
        assert!(!is_ad_page("https://github.com/", "https://news.com/", false));
        assert_eq!(count_ads(&["x.doubleclick.net", "news.com"], "https://news.com"), 1);
        assert!(!rules(&SITES, "sites.txt").is_empty());
        assert!(!rules(&POPUPS, "popups.txt").is_empty());
        assert!(is_ad_request("https://x.doubleclick.net/a", "https://news.com/"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
