//! Per-origin cosmetic filters. Only the native context menu can request a new rule.
//! The page never gets the rules for other sites or a web-message persistence API.
use super::*;

const FILE: &str = "element-rules.json";
const SCRIPT: &str = include_str!("../assets/element-filter.js");
const STOP: &str = "window[Symbol.for('madify.elements.v1')]?.stop?.()";

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Site {
    pub paused: bool,
    pub selectors: Vec<String>,
}

pub(super) type Rules = HashMap<String, Site>;

pub(super) fn origin(url: &str) -> Option<&str> {
    let o = crate::note::origin(url)?;
    ((o.starts_with("https://") || o.starts_with("http://")) && !o.contains('@') && o.len() <= 400)
        .then_some(o)
}

pub(super) fn load_rules(dir: &std::path::Path, private: bool) -> Rules {
    if private {
        return Rules::new();
    }
    let mut rules = load::<Rules>(dir, FILE).unwrap_or_default();
    rules.retain(|o, s| {
        s.selectors.retain(|q| valid(q));
        origin(o) == Some(o.as_str()) && (s.paused || !s.selectors.is_empty())
    });
    rules
}

// Restrict untrusted script results to a short anchored path. No CSS declarations,
// URL values, comma lists, generic wildcards, pseudo-selectors or script fragments.
fn valid(q: &str) -> bool {
    fn name(s: &str) -> bool {
        !s.is_empty()
            && s.len() <= 80
            && !s.as_bytes()[0].is_ascii_digit()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }
    if let Some(id) = q.strip_prefix("asset:") {
        return (1..=8).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if q.len() > 240 {
        return false;
    }
    let mut parts = q.split('>');
    let Some((tag, key)) = parts.next().and_then(|s| s.split_once(['#', '.'])) else {
        return false;
    };
    if !name(tag) || !name(key) || matches!(tag, "html" | "body" | "main" | "form" | "nav") {
        return false;
    }
    parts.enumerate().all(|(i, p)| {
        i < 5
            && p.split_once(":nth-of-type(").is_some_and(|(tag, n)| {
                name(tag)
                    && n.strip_suffix(')')
                        .is_some_and(|n| n.parse::<u32>().is_ok_and(|n| n > 0))
            })
    })
}

impl App {
    fn temporary_rules(&self, i: usize) -> bool {
        self.private || self.tabs[i].burn.is_some()
    }

    pub(super) fn element_site(&self, i: usize, o: &str) -> Option<&Site> {
        if self.temporary_rules(i) {
            self.private_elements.get(o)
        } else {
            self.elements.get(o)
        }
    }

    pub(super) fn apply_elements(&self, i: usize) {
        let Some(v) = &self.tabs[i].view else { return };
        if !crate::shield::full(&v.source()) {
            v.run_element_script(STOP, None);
            return;
        }
        let url = v.source();
        let Some(o) = origin(&url) else { return };
        let site = self.element_site(i, o);
        let auto = !site.is_some_and(|s| s.paused);
        let selectors = site.map_or(&[][..], |s| s.selectors.as_slice());
        let args = serde_json::json!([o, auto, selectors]);
        v.run_element_script(&format!("{SCRIPT}(...{args})"), None);
    }

    pub(super) fn pick_element(&self, id: u64, o: String, at: POINT) {
        let t = &self.tabs[self.active];
        let Some(v) = &t.view else { return };
        if !crate::shield::full(&t.url) || t.id != id || origin(&v.source()) != Some(o.as_str()) {
            return;
        }
        let key = serde_json::json!(o);
        let js = format!("location.origin==={key} ? window[Symbol.for('madify.elements.v1')]?.pick({}, {}) : null", at.x, at.y);
        v.run_element_script(&js, Some((id, o)));
    }

    pub(super) fn edit_elements(&mut self, id: u64, o: String, action: Edit) {
        let i = self.active;
        let t = &self.tabs[i];
        if !crate::shield::full(&t.url)
            || t.id != id
            || !t
                .view
                .as_ref()
                .is_some_and(|v| origin(&v.source()) == Some(o.as_str()))
        {
            return;
        }
        let private = self.temporary_rules(i);
        let rules = if private {
            &mut self.private_elements
        } else {
            &mut self.elements
        };
        if let Edit::Block(ref q) = action {
            if !valid(q) {
                let message = if q == "temporary" {
                    "Disembunyikan sampai halaman dimuat ulang"
                } else {
                    "Elemen ini tidak dapat diblokir"
                };
                self.modals.push(Modal::Msg(tr(message).into()));
                return;
            }
        }
        let site = rules.entry(o.clone()).or_default();
        match action {
            Edit::Block(q) => {
                site.selectors.retain(|x| x != &q);
                if site.selectors.len() >= 100 {
                    site.selectors.remove(0);
                }
                site.selectors.push(q);
            }
            Edit::Undo => {
                site.selectors.pop();
            }
            Edit::Toggle => site.paused = !site.paused,
        }
        if !site.paused && site.selectors.is_empty() {
            rules.remove(&o);
        }
        if !private {
            Self::store(
                &self.dir,
                &mut self.save_warned,
                &mut self.modals,
                FILE,
                rules,
            );
        }
        for (j, tab) in self.tabs.iter().enumerate() {
            if private == self.temporary_rules(j)
                && (i == j || origin(&tab.url) == Some(o.as_str()))
            {
                self.apply_elements(j);
            }
        }
    }
}

pub enum Edit {
    Block(String),
    Undo,
    Toggle,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn origin_excludes_credentials_and_paths() {
        assert_eq!(
            origin("https://one.example:8000/path?token=x"),
            Some("https://one.example:8000")
        );
        for url in [
            "file:///abc",
            "https://a@b.org/",
            "httpx://x/",
            "madify://home",
        ] {
            assert_eq!(origin(url), None);
        }
    }

    #[test]
    fn rules_only_accept_anchored_paths() {
        assert!(valid("div#floating-ad>img:nth-of-type(1)"));
        assert!(valid("aside.sticky_13"));
        assert!(valid("asset:2f8e11"));
        assert!(!valid("asset:secret"));
        assert!(!valid("asset:123456789"));
        for q in [
            "*",
            "body.root",
            "div#a,main",
            "img[src]",
            "a#test{color:red}",
            "div#foo>p:nth-of-type(0)",
            "a#x:has(p)",
        ] {
            assert!(!valid(q), "{q}");
        }
    }
}
