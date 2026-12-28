//! Only submission from the address editor can start a web search.
use super::*;
use navigation::Hit;
use td_ui::chrome::Button;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Provider {
    #[default]
    Duck,
    Google,
    Bing,
    Off,
}

impl Provider {
    pub(super) fn read(profile: &Profile) -> Self {
        let mut provider = Self::default();
        profile.each(&profile::SEARCH, |k, v| {
            if k == b"provider" {
                provider = match v {
                    b"duck" => Self::Duck,
                    b"google" => Self::Google,
                    b"bing" => Self::Bing,
                    _ => Self::Off,
                };
            }
        });
        provider
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Duck => "Search: DuckDuckGo",
            Self::Google => "Search: Google",
            Self::Bing => "Search: Bing",
            Self::Off => "Search: off",
        }
    }

    fn endpoint(self) -> Option<&'static str> {
        match self {
            Self::Duck => Some("https://duckduckgo.com/?"),
            Self::Google => Some("https://www.google.com/search?"),
            Self::Bing => Some("https://www.bing.com/search?"),
            Self::Off => None,
        }
    }
}

fn query(input: &str) -> Option<&str> {
    let text = input.trim();
    if let Some(term) = text.strip_prefix('?') {
        return Some(term.trim());
    }
    // Keep single-label hosts, addresses with spaces in the path and
    // malformed URLs on the address path, even if parsing will fail.
    let (first, _) = text.split_once(char::is_whitespace)?;
    (first.chars().all(|c| c.is_alphanumeric() || c == '-') && !text.chars().any(char::is_control))
        .then_some(text)
}

impl App {
    pub(super) fn cycle_search(&mut self) {
        use Provider::*;
        let (next, value): (_, &[u8]) = match self.provider {
            Duck => (Google, b"google"),
            Google => (Bing, b"bing"),
            Bing => (Off, b"off"),
            Off => (Duck, b"duck"),
        };
        if !self.private {
            if let Ok(profile) = &self.profile {
                let mut txn = profile.writing();
                txn.put(&profile::SEARCH, b"provider", value);
                if txn.commit().is_err() {
                    self.message = Some(Cow::Borrowed("search setting could not be saved"));
                    return;
                }
            }
        }
        self.provider = next;
        self.message = Some(Cow::Borrowed(next.label()));
    }

    pub(super) fn start_search(&mut self) {
        if self.provider == Provider::Off {
            self.message = Some(Cow::Borrowed("search is off in the browser menu"));
            return;
        }
        self.focus = Focus::Address;
        self.let_suggestions_go();
        if self.address.set_text("? ").is_err() {
            self.message = Some(Cow::Borrowed("no room for the search"));
        }
    }

    pub(super) fn submit_address(&mut self) {
        self.let_suggestions_go();
        if let Some(named) = self.named_session(self.address.text()) {
            if self.open_session(named) {
                self.show_address();
                self.focus = Focus::Page;
            }
            return;
        }
        let text = self.address.text();
        let reference = if let Some(term) = query(text) {
            let Some(base) = self.provider.endpoint() else {
                self.message = Some(Cow::Borrowed("search is off in the browser menu"));
                return;
            };
            if term.is_empty() {
                self.message = Some(Cow::Borrowed("enter search terms"));
                return;
            }
            let mut buffer = [0u8; td_url::MAX_URL];
            let mut out = buffer.as_mut_slice();
            if out.write_all(base.as_bytes()).is_err()
                || td_url::form_urlencoded([("q", term)], &mut |s| out.write_all(s.as_bytes()))
                    .is_err()
            {
                self.message = Some(Cow::Borrowed("search is too long"));
                return;
            }
            let len = td_url::MAX_URL - out.len();
            let Some(url) = buffer.get(..len).and_then(|s| std::str::from_utf8(s).ok()) else {
                return;
            };
            td_url::address(url)
        } else {
            td_url::address(text)
        };
        match reference {
            Ok(reference) => self.follow(reference, Chooser::Person),
            Err(why) => self.message = Some(why.into()),
        }
    }

    pub(super) fn search_hint(&self) -> Option<&'static str> {
        (self.focus == Focus::Address && query(self.address.text()).is_some())
            .then(|| self.provider.label())
    }

    pub(super) fn start_buttons(&self) -> impl Iterator<Item = (Button, Hit, &'static str)> {
        let page = self.page_rect();
        let surface = self.surface;
        let scale = self.scale();
        let row = ROW as i64 * scale;
        let gap = 8 * scale;
        let available = i64::from(page.width) - 2 * gap;
        let minimum = 21 * CELL_WIDTH as i64 * scale;
        let cols = if available >= 2 * minimum + gap { 2 } else { 1 };
        let width = ((available + gap) / cols - gap).min(256 * scale);
        let x = page.x + (i64::from(page.width) - (width + gap) * cols + gap) / 2;
        let show = matches!(self.current.doc.body, Body::Blank)
            && self.current.held.is_none()
            && self.loading.is_none()
            && self.current.visible_url().is_none()
            && width >= minimum;
        let actions = [
            (Start::Search, self.provider.label()),
            (Start::Reopen, "Reopen closed tab"),
            (Start::Manage, "Manage bookmarks"),
            (Start::Find, "Search history"),
            (Start::Tabs, "Search tabs"),
            (Start::Downloads, "Downloads"),
            (Start::Bookmarks, "Bookmarks"),
            (Start::History, "History"),
            (Start::Settings, "Settings"),
            (Start::Keys, "Keyboard shortcuts"),
        ];
        let rows = (actions.len() as i64 + cols - 1) / cols;
        let start = page.y + (i64::from(page.height) - rows * (row + gap) + gap).max(0) / 3;
        actions
            .into_iter()
            .enumerate()
            .filter_map(move |(i, (action, label))| {
                let x = x + i as i64 % cols * (width + gap);
                let y = start + i as i64 / cols * (row + gap);
                if !show || y + row > page.y + i64::from(page.height) {
                    return None;
                }
                let button = Button::new(
                    surface,
                    Rect {
                        x,
                        y,
                        width: width as u32,
                        height: row as u32,
                    },
                )?;
                Some((button, Hit::Start(action), label))
            })
    }

    pub(super) fn start_enabled(&self, action: Start) -> bool {
        match action {
            Start::Search => self.provider != Provider::Off,
            Start::Bookmarks | Start::Manage => self.profile.is_ok(),
            Start::History | Start::Find => !self.private && self.profile.is_ok(),
            Start::Tabs | Start::Settings | Start::Downloads | Start::Keys => true,
            Start::Reopen => self.tabs.can_reopen(),
        }
    }

    pub(super) fn start_action(&mut self, action: Start) {
        self.let_suggestions_go();
        match action {
            Start::Search => self.start_search(),
            Start::Bookmarks => self.show_bookmarks(),
            Start::History => self.show_history(),
            Start::Reopen => self.reopen_tab(),
            Start::Tabs => self.search_tabs(),
            Start::Manage => self.search_library(tab_tools::Collection::Bookmarks),
            Start::Find => self.search_library(tab_tools::Collection::History),
            Start::Downloads => self.open_downloads(),
            Start::Settings => self.open_settings(),
            Start::Keys => self.show_keys = true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Start {
    Search,
    Bookmarks,
    History,
    Reopen,
    Tabs,
    Find,
    Manage,
    Downloads,
    Settings,
    Keys,
}
