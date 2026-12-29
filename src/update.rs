//! Updates: read the latest release on GitHub, download its installer, and match the SHA-256 digest. The repository
//! address comes from `repository` in Cargo.toml.
use crate::google::{http, sha256};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct News {
    pub version: String,
    url: String,
    sha: String,
}

pub enum Msg {
    News(News),
    Ready(PathBuf),
    Failed(String),
}

const SETUP: &str = "Madify-Setup.exe";

/// (release API address, trusted prefix of download addresses)
pub fn source() -> Option<(String, String)> {
    if let Some(t) = option_env!("MADIFY_UJI_UPDATE") {
        return Some((format!("{t}latest"), t.into())); // only for test builds
    }
    let repo = env!("CARGO_PKG_REPOSITORY").trim_end_matches('/');
    let path = repo.strip_prefix("https://github.com/")?;
    Some((format!("https://api.github.com/repos/{path}/releases/latest"), format!("{repo}/releases/download/")))
}

fn numbers(v: &str) -> Option<[u32; 3]> {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let mut n = [0; 3];
    for (i, p) in v.split('.').enumerate() {
        *n.get_mut(i)? = p.parse().ok()?;
    }
    Some(n)
}

/// True when `new` is newer than `now`. An unreadable version does not count as newer.
fn newer(new: &str, now: &str) -> bool {
    matches!((numbers(new), numbers(now)), (Some(a), Some(b)) if a > b)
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

/// The latest release, when it is newer than this version and its installer has a valid 64-hex SHA-256 digest.
pub fn check(api: &str, trusted: &str) -> Option<News> {
    let raw = http("GET", api, "Accept: application/vnd.github+json", &[]).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    let tag = v.get("tag_name")?.as_str()?;
    if !newer(tag, env!("CARGO_PKG_VERSION")) {
        return None;
    }
    let a = v.get("assets")?.as_array()?.iter().find(|a| a.get("name").and_then(|n| n.as_str()) == Some(SETUP))?;
    let url = a.get("browser_download_url")?.as_str()?;
    let sha = a.get("digest")?.as_str()?.strip_prefix("sha256:")?;
    if !is_valid_sha256(sha) || !is_trusted_url(url, trusted) {
        return None;
    }
    Some(News { version: tag.trim_start_matches(['v', 'V']).into(), url: url.into(), sha: sha.to_ascii_lowercase() })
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
    let file = dir.join(SETUP);
    let part = dir.join(format!("{SETUP}.part"));
    std::fs::write(&part, &raw).map_err(|e| e.to_string())?;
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
