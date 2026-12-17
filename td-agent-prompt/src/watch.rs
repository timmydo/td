//! Agent-picture opcode 19. Entry order is the wire tag.

pub struct WatchTarget {
    pub name: &'static str,
    apps: &'static [&'static str],
    pub terminal: bool,
}

impl WatchTarget {
    const fn new(name: &'static str, apps: &'static [&'static str], terminal: bool) -> Self {
        Self {
            name,
            apps,
            terminal,
        }
    }

    pub fn from_tag(tag: u8) -> Option<&'static Self> {
        WATCH_TARGETS.get(usize::from(tag))
    }

    pub fn includes(&self, app: &str) -> bool {
        self.apps.is_empty() || self.apps.contains(&app)
    }
}

pub const WATCH_TARGETS: &[WatchTarget] = &[
    WatchTarget::new("all", &[], false),
    WatchTarget::new("term", &["td-term"], true),
    WatchTarget::new("mail", &["td-mail"], false),
    WatchTarget::new("news", &["td-news"], false),
    WatchTarget::new("web", &["td-web"], false),
    WatchTarget::new("firefox", &["firefox", "org.mozilla.firefox"], false),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_tags_select_only_the_requested_group() {
        assert!(WATCH_TARGETS.len() <= u8::BITS as usize);
        for (tag, name, app) in [
            (0, "all", "other"),
            (1, "term", "td-term"),
            (2, "mail", "td-mail"),
            (3, "news", "td-news"),
            (4, "web", "td-web"),
            (5, "firefox", "firefox"),
            (5, "firefox", "org.mozilla.firefox"),
        ] {
            let target = WatchTarget::from_tag(tag);
            assert!(target.is_some_and(|t| t.name == name && t.terminal == (tag == 1)));
            for t in WATCH_TARGETS {
                assert_eq!(t.includes(app), t.name == "all" || t.name == name);
            }
        }
        assert!(WatchTarget::from_tag(u8::MAX).is_none());
    }
}
