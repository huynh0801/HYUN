//! Updates: read the latest HYUN release on GitHub, download its installer, and strictly verify its SHA-256 digest.
//! By default, upstream `madriztra/Madify` is rejected so HYUN is never overwritten with stock Madify.
use crate::google::{http, sha256};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct News {
    pub version: String,
    asset: String,
    url: String,
    sha: String,
}

pub enum Msg {
    News(News),
    Ready(PathBuf),
    Failed(String),
}

const SETUP_HYUN: &str = "HYUN-Setup.exe";
const SETUP_LEGACY: &str = "Madify-Setup.exe";
const UPSTREAM_MADIFY: &str = "madriztra/madify";

fn is_safe_asset_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("..")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.chars().any(char::is_whitespace)
}

/// Match `HYUN-Setup.exe` or versioned `HYUN-Setup-*.exe` (e.g. `HYUN-Setup-1.0-RC2.exe`, `HYUN-Setup-1.0.0.exe`).
fn is_hyun_setup_asset(name: &str) -> bool {
    if !is_safe_asset_name(name) {
        return false;
    }
    let low = name.to_ascii_lowercase();
    low == "hyun-setup.exe" || (low.starts_with("hyun-setup-") && low.ends_with(".exe") && low.len() > "hyun-setup-.exe".len())
}

/// Build `(release API address, trusted download prefix)` for a GitHub repo URL.
/// Rejects non-HTTPS, non-GitHub URLs, and upstream `madriztra/Madify`.
/// Prerelease builds (`-rc`, `-beta`) query `/releases?per_page=10` because GitHub's `/releases/latest`
/// omits pre-releases; stable builds query `/releases/latest`.
pub fn source_for_version(repo: &str, current_ver: &str) -> Option<(String, String)> {
    let repo = repo.trim().trim_end_matches('/');
    let path = repo.strip_prefix("https://github.com/")?;
    let mut segs = path.split('/');
    let owner = segs.next().filter(|s| !s.is_empty())?;
    let name = segs.next().filter(|s| !s.is_empty())?;
    if segs.next().is_some() {
        return None;
    }
    if format!("{owner}/{name}").eq_ignore_ascii_case(UPSTREAM_MADIFY) {
        return None;
    }
    let endpoint = if current_ver.contains('-') { "releases?per_page=10" } else { "releases/latest" };
    Some((
        format!("https://api.github.com/repos/{owner}/{name}/{endpoint}"),
        format!("https://github.com/{owner}/{name}/releases/download/"),
    ))
}

pub fn source_for(repo: &str) -> Option<(String, String)> {
    source_for_version(repo, env!("CARGO_PKG_VERSION"))
}

/// (release API address, trusted prefix of download addresses)
pub fn source() -> Option<(String, String)> {
    if let Some(t) = option_env!("MADIFY_UJI_UPDATE") {
        return Some((format!("{t}latest"), t.into())); // only for test builds
    }
    if let Some(repo) = option_env!("HYUN_UPDATE_REPO") {
        return source_for(repo);
    }
    source_for(env!("CARGO_PKG_REPOSITORY"))
}

/// Parse semantic version into `([major, minor, patch], is_final, prerelease_num)`.
/// Final releases rank higher than prereleases of the same numeric tuple (`1.0.0 > 1.0.0-rc2 > 1.0.0-rc1`).
fn version_key(v: &str) -> Option<([u32; 3], bool, u32)> {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let mut n = [0u32; 3];
    for (i, p) in core.split('.').enumerate() {
        *n.get_mut(i)? = p.parse().ok()?;
    }
    let (is_final, pre_num) = match pre {
        None => (true, 0),
        Some(p) => {
            let digits: String = p.chars().filter(|c| c.is_ascii_digit()).collect();
            (false, digits.parse().unwrap_or(0))
        }
    };
    Some((n, is_final, pre_num))
}

/// True when `new` is newer than `now`. An unreadable version does not count as newer.
fn newer(new: &str, now: &str) -> bool {
    matches!((version_key(new), version_key(now)), (Some(a), Some(b)) if a > b)
}

fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_trusted_url(url: &str, trusted: &str) -> bool {
    if url.contains("..") || url.chars().any(char::is_whitespace) {
        return false;
    }
    let low_u = url.to_ascii_lowercase();
    let low_t = trusted.to_ascii_lowercase();
    let transport_ok = low_u.starts_with("https://")
        || (low_t.starts_with("http://127.0.0.1:") && low_u.starts_with("http://127.0.0.1:"));
    transport_ok && low_u.starts_with(&low_t)
}

fn extract_release(v: &serde_json::Value, trusted: &str, current_ver: &str) -> Option<News> {
    if v.get("draft").and_then(|d| d.as_bool()) == Some(true) {
        return None;
    }
    let allow_pre = current_ver.contains('-');
    if !allow_pre && v.get("prerelease").and_then(|p| p.as_bool()) == Some(true) {
        return None;
    }
    let tag = v.get("tag_name")?.as_str()?;
    if !newer(tag, current_ver) {
        return None;
    }
    let assets = v.get("assets")?.as_array()?;
    let a = assets
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()).is_some_and(|n| n.eq_ignore_ascii_case(SETUP_HYUN)))
        .or_else(|| assets.iter().find(|a| a.get("name").and_then(|n| n.as_str()).is_some_and(is_hyun_setup_asset)))
        .or_else(|| assets.iter().find(|a| a.get("name").and_then(|n| n.as_str()) == Some(SETUP_LEGACY)))?;
    let asset = a.get("name")?.as_str()?.to_string();
    let url = a.get("browser_download_url")?.as_str()?;
    let sha = a.get("digest")?.as_str()?.strip_prefix("sha256:")?;
    if !is_valid_sha256(sha) || !is_trusted_url(url, trusted) {
        return None;
    }
    Some(News {
        version: tag.trim_start_matches(['v', 'V']).into(),
        asset,
        url: url.into(),
        sha: sha.to_ascii_lowercase(),
    })
}

/// The latest release, when it is newer than this version and its installer has a valid 64-hex SHA-256 digest.
/// Supports both `/releases/latest` (single object) and `/releases?per_page=10` (array including pre-releases).
pub fn check(api: &str, trusted: &str) -> Option<News> {
    let raw = http("GET", api, "Accept: application/vnd.github+json", &[]).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    let current = env!("CARGO_PKG_VERSION");
    if let Some(arr) = v.as_array() {
        arr.iter()
            .filter_map(|item| extract_release(item, trusted, current))
            .max_by_key(|n| version_key(&n.version))
    } else {
        extract_release(&v, trusted, current)
    }
}

/// Download the installer into `dir` atomically. A file whose digest does not match is never committed.
pub fn fetch(n: &News, dir: &Path) -> Result<PathBuf, String> {
    if !is_valid_sha256(&n.sha) {
        return Err("Invalid SHA-256".into());
    }
    let raw = http("GET", &n.url, "", &[])?;
    if raw.is_empty() {
        return Err("Empty installer payload".into());
    }
    let got: String = sha256(&raw).iter().map(|b| format!("{b:02x}")).collect();
    if got != n.sha {
        return Err("SHA-256".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let file = dir.join(&n.asset);
    let part = dir.join(format!("{}.part", n.asset));
    std::fs::write(&part, &raw).map_err(|e| e.to_string())?;
    // Re-verify written bytes on disk before atomic rename so truncated/corrupted writes are rejected.
    let written = std::fs::read(&part).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        e.to_string()
    })?;
    let disk_sha: String = sha256(&written).iter().map(|b| format!("{b:02x}")).collect();
    if disk_sha != n.sha {
        let _ = std::fs::remove_file(&part);
        return Err("SHA-256 disk verify".into());
    }
    if let Err(e) = std::fs::rename(&part, &file) {
        let _ = std::fs::remove_file(&part);
        return Err(e.to_string());
    }
    Ok(file)
}

#[cfg(test)]
#[path = "update_test.rs"]
mod tests;
