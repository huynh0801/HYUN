//! Exact-host ad policy. The normal profile persists only the exceptions.
//! A private window reads the initial policy and keeps its own changes in memory.
use crate::store;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{cell::RefCell, collections::BTreeMap, path::Path};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Full,
    Popups,
    Off,
}

pub type Sites = BTreeMap<String, Mode>;
pub const FILE: &str = "site-shields.json";
thread_local! {
    static SITES: RefCell<Sites> = const { RefCell::new(Sites::new()) };
}

pub fn host(url: &str) -> Option<&str> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return None;
    }
    let h = store::host_of(url);
    valid(h).then_some(h)
}

fn valid(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        })
}

pub fn load(dir: &Path) -> Sites {
    let mut sites: Sites = store::load(dir, FILE).unwrap_or_default();
    sites.retain(|h, mode| {
        valid(h) && !h.bytes().any(|b| b.is_ascii_uppercase()) && *mode != Mode::Full
    });
    install(sites.clone());
    sites
}

pub fn install(sites: Sites) {
    SITES.with(|s| s.replace(sites));
}
pub fn current() -> Sites {
    SITES.with(|s| s.borrow().clone())
}

pub fn mode(url: &str) -> Mode {
    if !crate::engine::ADBLOCK.get() {
        return Mode::Off;
    }
    SITES.with(|s| {
        let sites = s.borrow();
        if sites.is_empty() {
            return Mode::Full;
        }
        host(url)
            .and_then(|h| sites.get(h))
            .copied()
            .unwrap_or(Mode::Full)
    })
}

pub fn full(url: &str) -> bool {
    mode(url) == Mode::Full
}

// Chromium's allowAllRequests applies to the main document and its child frames.
// URL anchors keep a site's exception from applying to siblings and subdomains.
fn network_rules(sites: &Sites) -> Vec<Value> {
    let mut rules = Vec::new();
    for host in sites.keys() {
        for scheme in ["https", "http"] {
            rules.push(json!({
                "id": rules.len() + 1, "priority": 100000,
                "action": {"type":"allowAllRequests"},
                "condition": {"resourceTypes":["main_frame"], "requestDomains":[host],
                    "urlFilter":format!("|{scheme}://{host}^")}
            }));
        }
    }
    rules
}

/// Always derive exclusions from the pristine manifest, so going back to green
/// restores both the network rules and cosmetic filtering.
pub fn configure(home: &Path, sites: &Sites) -> Option<bool> {
    // Clean up any legacy staged marker from older previews and regenerate full manifest if present.
    let legacy_staged = home.join("staged");
    let was_staged = legacy_staged.exists();
    if was_staged {
        let _ = std::fs::remove_file(&legacy_staged);
    }
    // Fast path on warm start or fresh unpack when there are no site exceptions.
    if !was_staged && sites.is_empty() && home.join("manifest.json").is_file() {
        let ex_path = home.join("exceptions.json");
        if std::fs::read(&ex_path).ok().as_deref() == Some(b"[]") {
            return Some(false);
        }
        if !ex_path.exists() {
            return std::fs::write(&ex_path, b"[]").ok().map(|_| false);
        }
    }
    let mut manifest: Value = store::load(home, "base-manifest.json")?;
    let rules = network_rules(sites);
    if !rules.is_empty() {
        manifest["declarative_net_request"]["rule_resources"]
            .as_array_mut()?
            .push(json!({"id":"exceptions", "enabled":true, "path":"exceptions.json"}));
        for content in manifest["content_scripts"].as_array_mut()? {
            let excluded = content["exclude_matches"].as_array_mut()?;
            excluded.extend(sites.keys().map(|h| json!(format!("*://{h}/*"))));
        }
    }
    let matches = |name: &str, value: &Value| {
        std::fs::read(home.join(name)).ok() == serde_json::to_vec(value).ok()
    };
    let rules = Value::Array(rules);
    let changed = !matches("exceptions.json", &rules) || !matches("manifest.json", &manifest);
    if changed
        && !(store::save(home, "exceptions.json", &rules)
            && store::save(home, "manifest.json", &manifest))
    {
        return None;
    }
    Some(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_hosts_are_exempt() {
        install(Sites::from([
            ("reader.test".into(), Mode::Popups),
            ("off.test".into(), Mode::Off),
        ]));
        assert_eq!(mode("https://reader.test:8443/page"), Mode::Popups);
        assert_eq!(mode("http://off.test/"), Mode::Off);
        for page in [
            "https://sub.reader.test/",
            "https://reader.test.evil.test/",
            "https://reader.test@other.test/",
            "https://other.test/?reader.test",
        ] {
            assert!(full(page));
        }
        assert!(host("https://*.test/").is_none());
        assert!(host("madify://home").is_none());
        let rules = network_rules(&current());
        assert_eq!(rules.len(), 4);
        assert!(rules
            .iter()
            .any(|r| r["condition"]["urlFilter"] == "|https://reader.test^"));
        install(Sites::new());
    }
}
