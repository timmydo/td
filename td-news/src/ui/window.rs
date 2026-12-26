//! The reader in a window: td-ui's widget window drives the `App` with
//! its inputs, polls the backend's channel each turn and presents the
//! frame the app paints. The window owns the Wayland connection, the
//! clipboard and the key list; the app owns every view and the document
//! pane, hands the window the selection a copy chord asked for, and
//! lists its keys for the key list `?` or `F1` shows.

use std::sync::mpsc;

use td_ui::keys::Section;
use td_ui::raster::{Raster, Surface};
use td_ui::window::{Clipboard, Flow, Handler, Input};

use super::App;
use crate::backend::{BackendCommand, BackendResponse};
use crate::cache::Cache;
use crate::config::Config;

/// The pace the terminal loop read its channel at, kept as the longest a
/// turn waits for the backend's answer; the window's own idle wait is
/// shorter still.
const POLL_MS: u64 = 120;

struct Session<'a> {
    app: App,
    cache: &'a Cache,
    cmd_tx: &'a mpsc::Sender<BackendCommand>,
    resp_rx: &'a mpsc::Receiver<BackendResponse>,
}

impl Session<'_> {
    fn search_until(
        &self,
        query: &str,
        out: &mut td_ui::window::FrameText,
        until: std::time::Instant,
    ) {
        use std::fmt::Write;
        let mut timed_out = false;
        let feeds = self.cache.list_feed_urls();
        let limit = (4000 / feeds.len().max(1)).max(128);
        let mut matches = td_ui::window::FrameText::default();
        let mut excerpt = td_ui::window::FrameText::default();
        for url in feeds {
            // A result needs at least one byte plus its newline.
            if out.as_str().len() >= 3999 {
                break;
            }
            if std::time::Instant::now() >= until {
                timed_out = true;
                break;
            }
            matches.clear();
            for hash in self.cache.get_feed_index(&url).unwrap_or_default() {
                if std::time::Instant::now() >= until {
                    timed_out = true;
                    break;
                }
                let Some(a) = self.cache.get_article(&hash) else {
                    continue;
                };
                excerpt.clear();
                if excerpt.excerpt(query, &a.title)
                    || excerpt.excerpt(query, &a.link)
                    || [&a.description, &a.content].iter().any(|s| {
                        !s.is_empty()
                            && excerpt.excerpt(
                                query,
                                td_html::to_text_within(
                                    s.as_bytes(),
                                    200,
                                    td_html::Limits {
                                        input: 8192,
                                        output: 32768,
                                    },
                                )
                                .trim_end()
                                .trim_end_matches(td_html::CUT_NOTICE),
                            )
                    })
                {
                    let _ = writeln!(matches, "{} {}", a.title, a.link);
                    matches.search_result(excerpt.as_str(), 512);
                    if matches.as_str().len() >= limit {
                        break;
                    }
                };
            }
            out.search_result(
                matches.as_str(),
                limit.min(4000usize.saturating_sub(out.as_str().len())),
            );
            if timed_out {
                break;
            }
        }
        if timed_out {
            let _ = writeln!(out, "Partial results. Search timed out.");
        }
    }
}

impl Handler for Session<'_> {
    fn desktop_actions(&self) -> &'static [td_ui::window::NativeAction] {
        use td_ui::window::NativeAction::*;
        if self.app.quitting || self.app.show_keys || self.app.url_picking || self.app.search_mode {
            return &[];
        }
        match self.app.view {
            super::View::FeedList => &[Next, Previous, Open],
            super::View::ArticleList => &[Next, Previous, Open, Back, OpenLink, Search],
            super::View::Article => &[Next, Previous, Back, OpenLink],
            super::View::Log => &[],
        }
    }

    fn desktop_action(&mut self, action: td_ui::window::NativeAction, text: &str) -> &'static str {
        use super::input::Key;
        use td_ui::window::NativeAction::*;
        if !self.desktop_actions().contains(&action) || !action.accepts(text) {
            return "Unavailable in this News view.";
        }
        let key = match action {
            Next if self.app.view == super::View::Article => Key::Char('n'),
            Previous if self.app.view == super::View::Article => Key::Char('p'),
            Next => Key::Down,
            Previous => Key::Up,
            Open => Key::Enter,
            Back => Key::Char('q'),
            OpenLink => Key::Char('o'),
            Search => {
                if self.app.search.set_text(text).is_err() {
                    return "The News search takes one line of at most 1 KiB.";
                }
                self.app.refilter(self.cache);
                self.app.selected_article = 0;
                self.app.pending_redraw = true;
                return "Feed filter applied. Read the updated article list.";
            }
            _ => return "Action unavailable.",
        };
        self.app.handle_key(key, "", self.cache, self.cmd_tx);
        "News received the action. Check the resulting view before reporting success."
    }

    fn desktop_search(&mut self, query: &str, out: &mut td_ui::window::FrameText) {
        self.search_until(
            query,
            out,
            std::time::Instant::now() + std::time::Duration::from_millis(350),
        );
    }

    fn app_id(&self) -> &str {
        "td-news"
    }

    fn title(&self) -> &str {
        "News"
    }

    fn input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) -> Flow {
        let quit = self.app.input(input, self.cache, self.cmd_tx);
        self.app.serve_clipboard(clipboard);
        if quit {
            Flow::Quit
        } else {
            Flow::Continue
        }
    }

    fn poll(&mut self, now: u64) -> Flow {
        // A backend that is gone answers nothing more; the reader stays up
        // on what it holds, as the terminal loop did, until the user quits.
        while let Ok(response) = self.resp_rx.try_recv() {
            self.app.handle_backend(response, self.cache);
        }
        self.app.tick(now);
        if self.app.quitting {
            Flow::Quit
        } else {
            Flow::Continue
        }
    }

    fn wait_ms(&self, _now: u64) -> u64 {
        POLL_MS
    }

    fn needs_redraw(&self) -> bool {
        self.app.pending_redraw
    }
    fn caret_redraw(&self) -> bool {
        self.app.caret_redraw
    }

    fn describes_frame(&self) -> bool {
        self.app.view != super::View::Log
    }

    fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<(), String> {
        self.paint_described(raster, surface, None)
    }

    fn paint_described(
        &mut self,
        raster: &mut Raster<'_, '_>,
        surface: Surface,
        text: Option<&mut td_ui::window::FrameText>,
    ) -> Result<(), String> {
        self.app.surface = surface;
        self.app.paint(raster, text)
    }

    fn notice(&mut self, message: &str) {
        crate::log::error(format!("window: {message}"));
    }

    fn keys(&self) -> Vec<Section> {
        self.app.key_sections()
    }

    fn take_show_keys(&mut self) -> bool {
        std::mem::take(&mut self.app.show_keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keybindings;
    use crate::testing::tempdir;
    use crate::ui::tests::{seed_cache, test_config, Board};
    use crate::ui::View;

    #[test]
    fn desktop_news_navigates_and_replaces_the_feed_filter() {
        use td_ui::window::NativeAction::*;
        let dir = td_fs::TempDir::new("news-native").unwrap();
        let cache = Cache::open_at(dir.path().join("test.tdkv")).unwrap();
        seed_cache(&cache, false);
        let (cmd_tx, _commands) = mpsc::channel();
        let (_responses, resp_rx) = mpsc::channel();
        let config = test_config();
        let mut session = Session {
            app: App::new(&config, &cache, true).unwrap(),
            cache: &cache,
            cmd_tx: &cmd_tx,
            resp_rx: &resp_rx,
        };
        assert_eq!(session.title(), "News");
        assert!(session.desktop_actions().contains(&Open));
        session.desktop_action(Open, "");
        assert_eq!(session.app.view, View::ArticleList);
        session.desktop_action(Search, "first");
        session.desktop_action(Search, "second");
        assert_eq!(session.app.search.text(), "second");
        session.desktop_action(Back, "");
        assert_eq!(session.app.view, View::FeedList);
        assert!(!session.desktop_actions().contains(&Search));
        session.app.view = View::Log;
        assert!(session.desktop_actions().is_empty());
    }

    /// The copy a chord asked for is offered to the clipboard before the
    /// handler's `input` returns, at the input that asked it, and once.
    #[test]
    fn the_copy_is_served_within_the_input_that_asked_it() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (_resp_tx, resp_rx) = mpsc::channel();
        let app = App::new(&config, &cache, true).expect("app");
        let mut session = Session {
            app,
            cache: &cache,
            cmd_tx: &cmd_tx,
            resp_rx: &resp_rx,
        };
        let mut results = td_ui::window::FrameText::default();
        let mut article = cache.list_all_articles().pop().unwrap();
        article.content = format!("<p class='bogusmatch'>content</p>{}", " ".repeat(8200));
        cache.put_articles(&[article]);
        results.search_result(&"x".repeat(4096), 3998);
        session.desktop_search("content", &mut results);
        assert_eq!(results.as_str().len(), 4000);
        results.clear();
        results.search_result(&"x".repeat(4096), 3999);
        session.search_until("content", &mut results, std::time::Instant::now());
        assert_eq!(results.as_str().len(), 3999);
        results.clear();
        results.search_result(&"x".repeat(4096), 3998);
        session.search_until("content", &mut results, std::time::Instant::now());
        assert!(results
            .as_str()
            .ends_with("Partial results. Search timed out.\n"));
        results.clear();
        session.desktop_search("too large to render", &mut results);
        assert!(results.as_str().is_empty());
        session.desktop_search("bogusmatch", &mut results);
        assert!(results.as_str().is_empty());
        session.desktop_search("CONTENT", &mut results);
        assert!(results.as_str().contains("content"));
        let mut board = Board::default();
        let key = |session: &mut Session<'_>, chord: &str, board: &mut Board| {
            session.input(
                Input::Key {
                    chord,
                    repeat: false,
                },
                board,
            )
        };
        for chord in ["Down", "Down", "Return", "Return"] {
            assert_eq!(key(&mut session, chord, &mut board), Flow::Continue);
        }
        // The frame between inputs loads the article into the pane.
        let surface = session.app.surface;
        let font = td_ui::font::pinned().unwrap();
        let mut pixels = vec![0; surface.width * surface.height * 4];
        let mut raster = Raster::new(&mut pixels, &font, surface, surface.width * 4).unwrap();
        let mut text = td_ui::window::FrameText::default();
        session
            .paint_described(&mut raster, surface, Some(&mut text))
            .unwrap();
        assert!(text.as_str().contains("News Article") && text.as_str().contains("content"));
        assert_eq!(key(&mut session, "C-a", &mut board), Flow::Continue);
        assert!(board.copies.is_empty());
        assert_eq!(key(&mut session, "C-c", &mut board), Flow::Continue);
        assert_eq!(board.copies.len(), 1);
        assert!(board.copies[0].contains("content"), "{}", board.copies[0]);
        assert!(session.app.copy.is_none(), "served once, within the input");
        assert_eq!(key(&mut session, "Down", &mut board), Flow::Continue);
        assert_eq!(board.copies.len(), 1);
        session.app.view = View::Log;
        assert!(!session.describes_frame());
    }

    /// `?` asks the window for its key list once and changes nothing of
    /// the reader's; the list leads with the view the reader is in, and
    /// in the search field `?` is a character of the search.
    #[test]
    fn question_mark_asks_for_the_key_list_and_leaves_the_view() {
        let dir = tempdir().expect("tempdir");
        let cache = Cache::open_at(dir.path().join("test.tdkv")).expect("cache");
        seed_cache(&cache, false);
        let config = test_config();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (_resp_tx, resp_rx) = mpsc::channel();
        let app = App::new(&config, &cache, true).expect("app");
        let mut session = Session {
            app,
            cache: &cache,
            cmd_tx: &cmd_tx,
            resp_rx: &resp_rx,
        };
        let mut board = Board::default();
        let mut key = |session: &mut Session<'_>, chord: &str| {
            let input = Input::Key {
                chord,
                repeat: false,
            };
            assert_eq!(session.input(input, &mut board), Flow::Continue);
        };
        let lead = |session: &Session<'_>| session.keys().first().map(|section| section.title);
        assert!(!session.take_show_keys());
        key(&mut session, "?");
        assert!(session.take_show_keys());
        assert!(!session.take_show_keys(), "an edge, taken once");
        assert_eq!(session.app.view, View::FeedList);
        assert_eq!(session.app.selected_feed, 0);
        assert_eq!(lead(&session), Some(keybindings::FEEDS));
        for chord in ["Down", "Down", "Return", "/", "?"] {
            key(&mut session, chord);
        }
        assert!(!session.take_show_keys(), "the search's character");
        assert_eq!(session.app.search.text(), "?");
        // F1 is the window's key, which opens the list over the search.
        assert_eq!(lead(&session), Some(keybindings::SEARCH));
        for chord in ["Backspace", "Return", "?"] {
            key(&mut session, chord);
        }
        assert!(session.take_show_keys());
        assert!(!session.app.search_mode);
        assert_eq!(session.app.view, View::ArticleList);
        assert_eq!(lead(&session), Some(keybindings::ARTICLES));
        key(&mut session, "Return");
        let open = session.app.open_article.as_ref().map(|a| a.hash.clone());
        assert!(open.is_some());
        key(&mut session, "?");
        assert!(session.take_show_keys());
        assert_eq!(session.app.view, View::Article);
        assert_eq!(
            session.app.open_article.as_ref().map(|a| a.hash.clone()),
            open
        );
        assert_eq!(lead(&session), Some(keybindings::ARTICLE));
    }
}

/// Runs the reader in a window on the compositor the environment names,
/// until the window closes or the app quits, however it does; the marks
/// that still wait for the worker are saved then.
pub fn run(
    config: &Config,
    cache: &Cache,
    cmd_tx: &mpsc::Sender<BackendCommand>,
    resp_rx: &mpsc::Receiver<BackendResponse>,
    offline: bool,
) -> Result<(), String> {
    let endpoint = td_ui::wayland::endpoint(
        std::env::var_os("WAYLAND_SOCKET"),
        std::env::var_os("WAYLAND_DISPLAY"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    )?;
    let stream = td_ui::wayland::connect(endpoint)?;
    let mut session = Session {
        app: App::new(config, cache, offline)?,
        cache,
        cmd_tx,
        resp_rx,
    };
    let typeface = td_ui::pinned_face::load_or_note(
        "td-news",
        std::env::var_os(td_ui::pinned_face::SETTING).as_deref(),
    );
    let ended = td_ui::window::run(&mut session, stream, std::env::temp_dir(), typeface);
    let saved = session.app.finish(cache).map_err(|error| {
        td_alloc::format_in(
            &session.app.admission,
            format_args!("the last articles marked read or unread were not saved: {error}"),
        )
        .unwrap_or_default()
    });
    ended.and(saved)
}
